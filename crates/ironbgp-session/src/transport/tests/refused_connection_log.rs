//! Issue #651: a peer connects as often as it likes, so each connection that
//! is refused is counted, and the lines about them are bounded.
//!
//! What becomes of each connection is RFC 4271's: §6.8, a second connection
//! while Established is closed; §6.2, an OPEN with an unacceptable AS is
//! answered with OPEN Message Error / Bad Peer AS. The numbers of lines are
//! ADR-097's: five events in full in any hour, and a summary ten minutes after
//! the first one that was not.

use std::collections::BTreeMap;

use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tracing::Level;

use super::collision_failures::{Bench, SECOND, expect_keepalive, next, open, open_confirm, say};
use super::failed_connection_log::{Line, Lines, end};
use super::*;

const REFUSED: &str = "ironbgp_session_connections_refused_total";
const SUMMARY: &str = "more connections from the peer refused";
const DUPLICATE: &str = "BGP collision: already established";
const CONNECTIONS: u64 = 100;

struct Metrics {
    snapshotter: Snapshotter,
    _guard: metrics::LocalRecorderGuard<'static>,
}

impl Metrics {
    fn record() -> Self {
        let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
        Self {
            snapshotter: recorder.snapshotter(),
            _guard: metrics::set_default_local_recorder(recorder),
        }
    }

    /// The refused connections, by reason. Reading them starts them over.
    fn refused(&self) -> BTreeMap<String, u64> {
        self.snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == REFUSED)
            .map(|(key, _, _, value)| {
                let labels: BTreeMap<_, _> =
                    key.key().labels().map(|l| (l.key(), l.value())).collect();
                assert_eq!(labels.len(), 2, "{labels:?}");
                assert_eq!(labels["peer"], "127.0.0.1");
                let DebugValue::Counter(n) = value else {
                    panic!("{REFUSED} is no counter")
                };
                (labels["reason"].to_owned(), n)
            })
            .collect()
    }
}

fn only(reason: &str, n: u64) -> BTreeMap<String, u64> {
    [(reason.to_owned(), n)].into()
}

/// The lines an operator sees by default from `lines`: WARN and above, and the
/// session's at INFO.
fn shown(lines: &[Line]) -> Vec<&Line> {
    lines.iter().filter(|l| l.level <= Level::INFO).collect()
}

fn starting<'a>(lines: &[&'a Line], message: &str) -> Vec<&'a Line> {
    lines
        .iter()
        .filter(|l| l.message().starts_with(message))
        .copied()
        .collect()
}

/// An OPEN from an AS the session does not expect (§6.2).
fn wrong_as() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 64511,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(64511)],
    })
}

/// A flood of connections beside an Established session. The first is logged
/// at once; every one is counted, and is in exactly one line.
#[tokio::test(start_paused = true)]
async fn a_flood_of_duplicate_connections_is_counted_and_its_lines_are_bounded() {
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut config = test_config();
    config.hold_time = 0;
    let mut bench = Bench::start(config).await;
    let peer = open_confirm(&mut bench, 0).await;
    say(&peer, BgpMessage::Keepalive);
    bench.expect_established().await;
    lines.taken();

    drop(bench.incoming().await);
    tokio::time::sleep(SECOND).await;
    let taken = lines.taken();
    assert_eq!(starting(&shown(&taken), DUPLICATE).len(), 1, "{taken:?}");

    for _ in 1..CONNECTIONS {
        drop(bench.incoming().await);
        tokio::time::sleep(SECOND).await;
    }
    let taken = lines.taken();
    assert_eq!(starting(&shown(&taken), DUPLICATE).len(), 4, "{taken:?}");
    let all: Vec<&Line> = taken.iter().collect();
    assert_eq!(
        starting(&all, DUPLICATE).len() as u64,
        CONNECTIONS - 1,
        "the rest are at DEBUG"
    );
    assert_eq!(metrics.refused(), only("already_established", CONNECTIONS));

    // The flood has stopped, and what was left out is told of all the same.
    tokio::time::sleep(600 * SECOND).await;
    let taken = lines.taken();
    let shown = shown(&taken);
    let [summary] = starting(&shown, SUMMARY)[..] else {
        panic!("{taken:?}")
    };
    assert_eq!(summary.level, Level::WARN);
    assert_eq!(summary.fields["peer"], "127.0.0.1");
    assert_eq!(summary.fields["count"], (CONNECTIONS - 5).to_string());
    assert_eq!(summary.fields["seconds"], "600");
    assert_eq!(summary.fields["last_reason"], "already_established");
    end(bench.handle).await;
    assert!(starting(&lines.taken().iter().collect::<Vec<_>>(), SUMMARY).is_empty());
}

/// Candidates beside a session in `OpenConfirm`. Each writes two lines, that it
/// is rejected and its NOTIFICATION, and both are bounded. The peer still gets
/// each NOTIFICATION.
#[tokio::test(start_paused = true)]
async fn a_flood_of_refused_candidates_is_counted_and_its_lines_are_bounded() {
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut bench = Bench::start(test_config()).await;
    let _primary = open_confirm(&mut bench, 90).await;
    lines.taken();

    for _ in 0..CONNECTIONS {
        let mut candidate = bench.candidate().await;
        say(&candidate, wrong_as());
        let got = next(&mut candidate).await;
        assert!(
            matches!(&got, Some(BgpMessage::Notification(n))
                if n.error == NotificationError::OpenMessage(OpenMsgError::BadPeerAs)),
            "{got:?}"
        );
    }
    end(bench.handle).await;
    let taken = lines.taken();
    let shown = shown(&taken);
    assert_eq!(starting(&shown, "rejecting collision candidate").len(), 5);
    let sent: Vec<_> = starting(&shown, "NOTIFICATION sent")
        .into_iter()
        .filter(|l| l.fields.contains_key("connection"))
        .collect();
    assert_eq!(sent.len(), 5, "{sent:?}");
    // The session's end does not leave the rest untold.
    let [summary] = starting(&shown, SUMMARY)[..] else {
        panic!("{shown:?}")
    };
    assert_eq!(summary.fields["count"], (CONNECTIONS - 5).to_string());
    assert_eq!(summary.fields["last_reason"], "open");
    assert_eq!(metrics.refused(), only("open", CONNECTIONS));
}

/// An OPEN refused for its Role (RFC 9234 §4.2) has a line of its own, which
/// says what was wrong with it. Ours is Customer, and so is each candidate's.
#[tokio::test(start_paused = true)]
async fn the_role_mismatch_line_of_a_candidate_is_bounded_too() {
    use ironbgp_types::Role;

    let mut lines = Lines::capture_paused();
    let mut config = test_config();
    config.capabilities.push(Capability::Role(Role::Customer));
    let mut bench = Bench::start(config).await;
    let _primary = open_confirm(&mut bench, 90).await;
    lines.taken();
    for _ in 0..CONNECTIONS {
        let mut candidate = bench.candidate().await;
        say(&candidate, open(90, &[Capability::Role(Role::Customer)]));
        let got = next(&mut candidate).await;
        assert!(
            matches!(&got, Some(BgpMessage::Notification(n))
                if n.error == NotificationError::OpenMessage(OpenMsgError::RoleMismatch)),
            "{got:?}"
        );
    }
    let taken = lines.taken();
    let shown = shown(&taken);
    assert_eq!(starting(&shown, "BGP Role Mismatch").len(), 5);
    assert_eq!(shown.len(), 15, "{shown:?}");
}

/// The peer may instead close each candidate with a NOTIFICATION, whose text
/// it writes itself (RFC 9003), and which this side answers (RFC 4271 §8.2.2
/// `OpenSent`, Event 25). A flood of those is bounded in all its lines.
#[tokio::test(start_paused = true)]
async fn a_flood_of_candidates_the_peer_closes_is_bounded_in_every_line() {
    let metrics = Metrics::record();
    let mut lines = Lines::capture_paused();
    let mut bench = Bench::start(test_config()).await;
    let _primary = open_confirm(&mut bench, 90).await;
    lines.taken();

    for _ in 0..CONNECTIONS {
        let mut candidate = bench.candidate().await;
        let mut data = vec![4];
        data.extend(b"noon");
        say(
            &candidate,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                data,
            }),
        );
        let got = next(&mut candidate).await;
        assert!(matches!(&got, Some(BgpMessage::Notification(_))), "{got:?}");
    }
    let taken = lines.taken();
    let shown = shown(&taken);
    // Received, its text, and the answer, for each of five.
    assert_eq!(shown.len(), 15, "{shown:?}");
    assert_eq!(starting(&shown, "the peer sent a shutdown").len(), 5);
    assert_eq!(metrics.refused(), only("peer_notification", CONNECTIONS));
}

/// A collision that ends as it should is not a flood: the session's peer still
/// gets through, and the candidate that is adopted is not counted.
#[tokio::test(start_paused = true)]
async fn an_adopted_candidate_is_not_counted_as_refused() {
    let metrics = Metrics::record();
    let mut bench = Bench::start(test_config()).await;
    let _primary = open_confirm(&mut bench, 90).await;
    let mut candidate = bench.candidate().await;
    say(&candidate, open(90, &[]));
    expect_keepalive(&mut candidate).await;
    say(&candidate, BgpMessage::Keepalive);
    bench.expect_established().await;
    assert_eq!(metrics.refused(), BTreeMap::new());
}

/// Each check above fails without what it checks.
#[tokio::test(start_paused = true)]
async fn negative_controls_fail_their_checks() {
    use crate::mutants::{Mutant, activate};

    for mutant in [Mutant::LinesUnbounded, Mutant::RefusalUncounted] {
        let _mutant = activate(mutant);
        let metrics = Metrics::record();
        let mut lines = Lines::capture_paused();
        let mut bench = Bench::start(test_config()).await;
        let _primary = open_confirm(&mut bench, 90).await;
        for _ in 0..10 {
            let mut candidate = bench.candidate().await;
            say(&candidate, wrong_as());
            next(&mut candidate).await;
        }
        let taken = lines.taken();
        let logged = starting(&shown(&taken), "rejecting collision candidate").len();
        let counted = metrics.refused();
        match mutant {
            Mutant::LinesUnbounded => {
                assert_eq!((logged, counted), (10, only("open", 10)));
            }
            _ => assert_eq!((logged, counted), (5, BTreeMap::new())),
        }
    }
}
