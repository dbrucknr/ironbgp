//! Issue #647: the bound on automatic restarts counts the attempts the peer
//! refuses, not the connections.
//!
//! RFC 4486 §4, after a Cease of subcode Administrative Shutdown, Peer
//! De-configured, Connection Rejected or Out of Resources: "An implementation
//! SHOULD impose an upper bound on the number of consecutive automatic
//! retries. Once this bound is reached, the implementation would stop
//! re-trying any BGP connections until some administrative intervention". What
//! it bounds is retries. One retry can have two connections (RFC 4271 §6.8),
//! and is one retry whatever the peer sends on them; and one that establishes
//! the session over either of them was not refused.
//!
//! So with a limit of N the session makes its first attempt and N retries, and
//! no more. That number is the oracle. It is checked against the session's
//! dials, on a paused clock.

use std::num::NonZeroU32;

use metrics_util::debugging::{DebugValue, DebuggingRecorder};

use super::collision_failures::{
    Bench, SECOND, expect_fsm_error_in_open_sent, expect_keepalive, open, open_confirm, say,
};
use super::*;
use crate::fsm::State;

const LIMIT: u32 = 3;

async fn bench() -> Bench {
    let mut config = test_config();
    config.idle_hold.cease_retry_limit = NonZeroU32::new(LIMIT);
    Bench::start(config).await
}

fn refusal() -> BgpMessage {
    BgpMessage::Notification(NotificationMessage {
        error: NotificationError::Cease(CeaseError::ConnectionRejected),
        data: vec![],
    })
}

/// The peer refuses the connection.
fn refuse(peer: MockPeer) {
    say(&peer, refusal());
    drop(peer);
}

/// An attempt on one connection, which the peer refuses.
async fn refused_plainly(bench: &mut Bench) {
    refuse(open_confirm(bench, 90).await);
}

/// How the session's connection is refused while a collision candidate is
/// waiting. It is the candidate that carries on.
#[derive(Debug, Clone, Copy)]
enum OursRefused {
    /// In `OpenSent`, with the candidate's OPEN already in, so that the
    /// session has gone on over the candidate (#791).
    InOpenSent,
    /// In `OpenSent`, with the candidate's OPEN still to come.
    BeforeTheCandidatesOpen,
    /// The same, in `OpenConfirm`.
    InOpenConfirm,
}

const EVERY_OURS_REFUSED: [OursRefused; 3] = [
    OursRefused::InOpenSent,
    OursRefused::BeforeTheCandidatesOpen,
    OursRefused::InOpenConfirm,
];

impl OursRefused {
    /// One attempt up to the refusal: the candidate, in `OpenSent`, and
    /// whether its OPEN has been sent.
    async fn refuse_ours(self, bench: &mut Bench) -> (MockPeer, bool) {
        let (dial, _) = bench.dial().await;
        let mut ours = bench.connect(dial).await;
        if matches!(self, Self::InOpenConfirm) {
            say(&ours, open(90, &[]));
            expect_keepalive(&mut ours).await;
        }
        let theirs = bench.candidate().await;
        if matches!(self, Self::InOpenSent) {
            say(&theirs, open(90, &[]));
            assert_eq!(bench.validated().await, State::OpenSent);
            say(&ours, refusal());
            expect_fsm_error_in_open_sent(&mut ours).await;
            return (theirs, true);
        }
        refuse(ours);
        bench.reaches(State::Idle).await;
        (theirs, false)
    }

    /// One attempt up to the adoption of the candidate, in `OpenConfirm`.
    async fn carry_on(self, bench: &mut Bench) -> MockPeer {
        let (mut theirs, sent) = self.refuse_ours(bench).await;
        if !sent {
            say(&theirs, open(90, &[]));
        }
        expect_keepalive(&mut theirs).await;
        theirs
    }
}

/// One attempt, refused by the peer.
#[derive(Debug, Clone, Copy)]
enum Attempt {
    /// Both connections, the session's first; the candidate in `OpenConfirm`.
    OursThenTheirs(OursRefused),
    /// Both, the session's first; the candidate before its OPEN.
    OursThenSilentTheirs,
    /// Both, the candidate first.
    TheirsThenOurs,
    /// The candidate, and the session's own connection is then lost in
    /// `OpenConfirm` with no NOTIFICATION.
    TheirsAndOursLost,
    /// The session's, and the candidate is lost in `OpenConfirm` with no
    /// NOTIFICATION. The peer did refuse the attempt, once.
    OursAndTheirsLost(OursRefused),
    /// The session's, and the candidate closes before its OPEN.
    OursAndSilentTheirsLost,
    /// The session's own connection is lost in `OpenSent` with no
    /// NOTIFICATION, so the session dials again in the same attempt (RFC 4271
    /// §8.2.2 `OpenSent`, Event 18: to Active). The candidate is refused
    /// before or after that loss, and the new connection is lost too.
    TheirsAroundALossInOpenSent { refused_first: bool },
    /// The session's own connection is lost in `OpenConfirm` with no
    /// NOTIFICATION, and then the candidate is refused.
    OursLostThenTheirs,
}

const EVERY_ATTEMPT: [Attempt; 13] = [
    Attempt::OursThenTheirs(OursRefused::InOpenSent),
    Attempt::OursThenTheirs(OursRefused::BeforeTheCandidatesOpen),
    Attempt::OursThenTheirs(OursRefused::InOpenConfirm),
    Attempt::OursThenSilentTheirs,
    Attempt::TheirsThenOurs,
    Attempt::TheirsAndOursLost,
    Attempt::OursAndTheirsLost(OursRefused::InOpenSent),
    Attempt::OursAndTheirsLost(OursRefused::BeforeTheCandidatesOpen),
    Attempt::OursAndTheirsLost(OursRefused::InOpenConfirm),
    Attempt::OursAndSilentTheirsLost,
    Attempt::TheirsAroundALossInOpenSent {
        refused_first: true,
    },
    Attempt::TheirsAroundALossInOpenSent {
        refused_first: false,
    },
    Attempt::OursLostThenTheirs,
];

impl Attempt {
    async fn run(self, bench: &mut Bench) {
        match self {
            Self::OursThenTheirs(how) => refuse(how.carry_on(bench).await),
            Self::OursAndTheirsLost(how) => drop(how.carry_on(bench).await),
            Self::OursThenSilentTheirs => {
                let how = OursRefused::BeforeTheCandidatesOpen;
                refuse(how.refuse_ours(bench).await.0);
            }
            Self::OursAndSilentTheirsLost => {
                let how = OursRefused::BeforeTheCandidatesOpen;
                drop(how.refuse_ours(bench).await.0);
            }
            Self::TheirsThenOurs => {
                let (dial, _) = bench.dial().await;
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                refuse(bench.candidate().await);
                refuse(ours);
            }
            Self::TheirsAndOursLost => {
                let (dial, _) = bench.dial().await;
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let mut theirs = bench.candidate().await;
                say(&theirs, refusal());
                expect_fsm_error_in_open_sent(&mut theirs).await;
                drop(ours);
            }
            Self::TheirsAroundALossInOpenSent { refused_first } => {
                lose_in_open_sent(bench, refused_first).await;
                drop(open_confirm(bench, 90).await);
            }
            Self::OursLostThenTheirs => {
                let ours = open_confirm(bench, 90).await;
                let mut theirs = bench.candidate().await;
                drop(ours);
                bench.reaches(State::Idle).await;
                say(&theirs, refusal());
                expect_fsm_error_in_open_sent(&mut theirs).await;
            }
        }
    }
}

/// The session's connection is lost in `OpenSent`, and the candidate refused
/// before or after it. The session is in Active, in the same attempt.
async fn lose_in_open_sent(bench: &mut Bench, refused_first: bool) {
    let (dial, _) = bench.dial().await;
    let ours = bench.connect(dial).await;
    let mut theirs = bench.candidate().await;
    if refused_first {
        say(&theirs, refusal());
        expect_fsm_error_in_open_sent(&mut theirs).await;
        drop(ours);
        bench.reaches(State::Active).await;
    } else {
        drop(ours);
        bench.reaches(State::Active).await;
        say(&theirs, refusal());
        expect_fsm_error_in_open_sent(&mut theirs).await;
    }
}

/// How many attempts the session makes when each goes as `attempt`, up to one
/// more than the limit allows.
async fn attempts_made(attempt: Attempt) -> u32 {
    let mut bench = bench().await;
    for made in 0..=LIMIT + 1 {
        if made > 0 && !bench.dials_again().await {
            return made;
        }
        attempt.run(&mut bench).await;
    }
    LIMIT + 2
}

/// The first attempt and `LIMIT` retries, whichever connections the peer
/// refuses and in whichever order.
#[tokio::test(start_paused = true)]
async fn an_attempt_refused_on_both_connections_counts_once() {
    let mut wrong = vec![];
    for attempt in EVERY_ATTEMPT {
        let made = attempts_made(attempt).await;
        if made != LIMIT + 1 {
            wrong.push((attempt, made));
        }
    }
    assert!(wrong.is_empty(), "expected {}, got {wrong:?}", LIMIT + 1);
}

/// The last attempt the limit allows, with the session's connection refused:
/// if the candidate establishes, the attempt was not refused, and the session
/// is up. What came before is no longer consecutive with what comes after, so
/// the count starts again.
#[tokio::test(start_paused = true)]
async fn a_refused_duplicate_does_not_count_if_the_other_connection_establishes() {
    for how in EVERY_OURS_REFUSED {
        let mut bench = bench().await;
        for _ in 0..LIMIT {
            refused_plainly(&mut bench).await;
        }
        let theirs = how.carry_on(&mut bench).await;
        say(&theirs, BgpMessage::Keepalive);
        bench.expect_established().await;
        drop(theirs);
        let ended = bench.event().await;
        assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");

        for retry in 0..=LIMIT {
            assert!(bench.dials_again().await, "{how:?}: retry {retry}");
            refused_plainly(&mut bench).await;
        }
        assert!(!bench.dials_again().await, "{how:?}: past the limit");
    }
}

/// The same with the candidate refused, and the session establishing over its
/// next dial of that attempt.
#[tokio::test(start_paused = true)]
async fn a_refused_candidate_does_not_count_if_the_redial_establishes() {
    for refused_first in [true, false] {
        let mut bench = bench().await;
        for _ in 0..LIMIT {
            refused_plainly(&mut bench).await;
        }
        lose_in_open_sent(&mut bench, refused_first).await;
        let peer = open_confirm(&mut bench, 90).await;
        say(&peer, BgpMessage::Keepalive);
        bench.expect_established().await;
        drop(peer);
        let ended = bench.event().await;
        assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");

        for retry in 0..=LIMIT {
            assert!(bench.dials_again().await, "{refused_first}: retry {retry}");
            refused_plainly(&mut bench).await;
        }
        assert!(
            !bench.dials_again().await,
            "{refused_first}: past the limit"
        );
    }
}

/// The candidate outlives its attempt and is refused only once the next has
/// dialled. That is the refusal that reaches the limit. The attempt under way
/// is not cut short, and is the last.
#[tokio::test(start_paused = true)]
async fn a_refusal_during_the_next_attempt_counts_for_its_own() {
    let mut bench = bench().await;
    for _ in 0..LIMIT {
        refused_plainly(&mut bench).await;
    }
    let ours = open_confirm(&mut bench, 90).await;
    let mut theirs = bench.candidate().await;
    drop(ours);
    let (dial, _) = bench.dial().await;
    say(&theirs, refusal());
    expect_fsm_error_in_open_sent(&mut theirs).await;
    let mut last = bench.connect(dial).await;
    say(&last, open(90, &[]));
    expect_keepalive(&mut last).await;
    drop(last);
    assert!(!bench.dials_again().await);
}

/// `ironbgp_session_automatic_restarts_stopped_total` since the last call.
fn stops_reported(recorder: &DebuggingRecorder) -> u64 {
    recorder
        .snapshotter()
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgp_session_automatic_restarts_stopped_total")
        .map(|(.., value)| match value {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// #219: the peer's OPEN and its refusal arrive together, and the KEEPALIVE
/// that answers the OPEN cannot be written. The attempt was refused all the
/// same.
#[tokio::test(start_paused = true)]
async fn a_refusal_counts_when_a_write_fails_before_it_is_read() {
    let mut bench = bench().await;
    for retry in 0..=LIMIT {
        assert!(bench.dials_again().await, "attempt {retry}");
        let (dial, _) = bench.dial().await;
        let peer = bench.connect(dial).await;
        peer.fail_send.store(true, Ordering::SeqCst);
        say(&peer, open(90, &[]));
        refuse(peer);
        bench.reaches(State::Idle).await;
    }
    assert!(!bench.dials_again().await, "past the limit");
}

/// How the candidate ends that the last attempt waits on.
#[derive(Debug, Clone, Copy)]
enum LastCandidate {
    Refused,
    Lost,
    /// It never sends its OPEN, and its time runs out.
    Silent,
    /// Its OPEN is not acceptable: AS 0 (RFC 7607 §2).
    BadOpen,
}

/// While the last attempt waits on its candidate the session has not stopped;
/// when the candidate comes to nothing it has, once, and says so in
/// `ironbgp_session_automatic_restarts_stopped_total`.
#[tokio::test(start_paused = true)]
async fn the_last_attempt_ends_with_its_candidate() {
    for last in [
        LastCandidate::Refused,
        LastCandidate::Lost,
        LastCandidate::Silent,
        LastCandidate::BadOpen,
    ] {
        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let stopped = || stops_reported(&recorder);

        let mut bench = bench().await;
        for _ in 0..LIMIT {
            refused_plainly(&mut bench).await;
        }
        let how = OursRefused::BeforeTheCandidatesOpen;
        let (theirs, _) = how.refuse_ours(&mut bench).await;
        assert_eq!(stopped(), 0, "{last:?}: the candidate may yet establish");
        let _held = match last {
            LastCandidate::Refused => {
                refuse(theirs);
                None
            }
            LastCandidate::Lost => {
                drop(theirs);
                None
            }
            LastCandidate::Silent => Some(theirs),
            LastCandidate::BadOpen => {
                let mut bad = open(90, &[]);
                if let BgpMessage::Open(o) = &mut bad {
                    o.my_as = 0;
                    o.capabilities.clear();
                }
                say(&theirs, bad);
                Some(theirs)
            }
        };
        assert!(!bench.dials_again().await, "{last:?}");
        assert_eq!(stopped(), 1, "{last:?}");
    }
}

/// The administrative intervention, while the last attempt still waits on its
/// candidate: the count starts again, and the refusal before it is no longer
/// part of it when the candidate settles.
#[tokio::test(start_paused = true)]
async fn a_start_by_the_operator_ends_the_wait_for_the_candidate() {
    let mut bench = bench().await;
    for _ in 0..LIMIT {
        refused_plainly(&mut bench).await;
    }
    let how = OursRefused::BeforeTheCandidatesOpen;
    let (mut theirs, _) = how.refuse_ours(&mut bench).await;
    bench.handle.start().await;
    let _unanswered = bench.dial().await;
    say(&theirs, open(90, &[]));
    expect_keepalive(&mut theirs).await;
    drop(theirs);
    for retry in 0..=LIMIT {
        assert!(bench.dials_again().await, "attempt {retry}");
        refused_plainly(&mut bench).await;
    }
    assert!(!bench.dials_again().await);
}

/// The same with a candidate that comes to nothing: the bound that was
/// reached before the start does not stop the session after it.
#[tokio::test(start_paused = true)]
async fn a_candidate_lost_after_a_start_by_the_operator_stops_nothing() {
    let recorder = DebuggingRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut bench = bench().await;
    for _ in 0..LIMIT {
        refused_plainly(&mut bench).await;
    }
    let how = OursRefused::BeforeTheCandidatesOpen;
    let (theirs, _) = how.refuse_ours(&mut bench).await;
    bench.handle.start().await;
    let (dial, _) = bench.dial().await;
    refuse(theirs);
    let mut ours = bench.connect(dial).await;
    say(&ours, open(90, &[]));
    expect_keepalive(&mut ours).await;
    say(&ours, BgpMessage::Keepalive);
    bench.expect_established().await;
    assert_eq!(stops_reported(&recorder), 0);
}

/// The operator's stop, likewise. It is not the bound that stopped the
/// session, so nothing says it is, and a start dials.
#[tokio::test(start_paused = true)]
async fn a_stop_by_the_operator_ends_the_wait_for_the_candidate() {
    let recorder = DebuggingRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut bench = bench().await;
    for _ in 0..LIMIT {
        refused_plainly(&mut bench).await;
    }
    let how = OursRefused::BeforeTheCandidatesOpen;
    let (theirs, _) = how.refuse_ours(&mut bench).await;
    bench.handle.stop().await;
    assert!(!bench.dials_again().await);
    drop(theirs);
    assert_eq!(
        stops_reported(&recorder),
        0,
        "stopped by the operator, not by the bound"
    );
    bench.handle.start().await;
    tokio::time::timeout(SECOND, bench.dial()).await.unwrap();
}
