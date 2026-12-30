// daemon/mrai_timing_tests.rs — when an UPDATE reaches the session, under
// RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer and the per-peer
// `advertisement_interval` (issue #512, ADR-091).
//
// RFC 4271 §9.2.1.1 (fetched 2026-12-14; no RFC that updates 4271 amends it:
// 4724, 6286, 6608, 6793, 7606, 7607, 7705, 8212, 8654, 9072, 9687, 9774):
//
//   "The parameter MinRouteAdvertisementIntervalTimer determines the minimum
//    amount of time that must elapse between an advertisement and/or
//    withdrawal of routes to a particular destination by a BGP speaker to a
//    peer. This rate limiting procedure applies on a per-destination basis,
//    although the value of MinRouteAdvertisementIntervalTimer is set on a per
//    BGP peer basis."
//
//   "Two UPDATE messages sent by a BGP speaker to a peer that advertise
//    feasible routes and/or withdrawal of unfeasible routes to some common
//    set of destinations MUST be separated by at least
//    MinRouteAdvertisementIntervalTimer."
//
//   "If new routes are selected multiple times while awaiting the expiration
//    of MinRouteAdvertisementIntervalTimer, the last route selected SHALL be
//    advertised at the end of MinRouteAdvertisementIntervalTimer."
//
// §10: "The suggested default value for the MinRouteAdvertisementIntervalTimer
// on EBGP connections is 30 seconds." ... "on IBGP connections is 5 seconds."
//
// The expected times below come from those clauses and from ADR-091's
// recorded deviations, not from running the code:
//
// - a replacement inside the interval goes at its end, no earlier (MUST) and
//   no later ("SHALL be advertised at the end");
// - a peer's own `advertisement_interval` decides the interval; 0 holds
//   nothing; unset holds nothing toward any peer (the owner's decision,
//   ADR-091: §10's values are suggestions, and FRR's default is 0);
// - a first announcement has no earlier UPDATE to be separated from;
// - withdrawals, and an announcement after a withdrawal, are not held: the
//   recorded deviation of `crates/ironbgpd/RFC.md` §9.2.1.1 (RFC 1771
//   §9.2.3.1's exemption, which RFC 4271 dropped).
//
// "The wire" here is the session's UPDATE queue, the daemon's handoff to the
// TCP writer. Each queue has a recorder task that stamps what it receives on
// receipt. Time is tokio's paused clock: it moves only when every task waits,
// so a stamp is the virtual moment the daemon handed the UPDATE over, and the
// event loop's own timer wakes it (no test calls `flush_mrai_pending`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_rib::oracle::NextHopOracle;
use ironbgp_session::message::{Capability, PathAttribute, UpdateMessage};
use ironbgp_types::{AfiSafi, NextHop, Nlri, PeerType};
use tokio::sync::RwLock;
use tokio::time::Instant;
use tonic::Request;

use super::mutants::{self, Mutant};
use super::tests::make_state_configured;
use super::{DaemonState, run_event_loop};
use crate::grpc::origination_service;
use crate::proto::{
    self, OriginateRouteRequest, WithdrawOriginatedRouteRequest,
    origination_service_server::OriginationService,
};

const LOCAL_AS: u32 = 64496;

/// eBGP, no setting: none (ADR-091).
const EBGP_DEFAULT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// eBGP, `advertisement_interval = 0`, written out.
const EBGP_OFF: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));
/// eBGP, `advertisement_interval = 30`: RFC 4271 §10's suggested value, the
/// default before ADR-091's decision and the way to get it back.
const EBGP_THIRTY: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
/// eBGP, `advertisement_interval = 5`.
const EBGP_FIVE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4));
/// iBGP, no setting: none (ADR-091; also §9.2.1.1 option (b)).
const IBGP_DEFAULT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
/// iBGP, `advertisement_interval = 10`: the setting applies to iBGP too.
const IBGP_TEN: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 6));

/// Each peer, its type, AS and the interval §9.2.1.1 and ADR-091 give it.
const PEERS: [(IpAddr, PeerType, u32, Option<u16>, Duration); 6] = [
    (EBGP_DEFAULT, PeerType::External, 64497, None, secs(0)),
    (EBGP_OFF, PeerType::External, 64498, Some(0), secs(0)),
    (EBGP_THIRTY, PeerType::External, 64500, Some(30), secs(30)),
    (EBGP_FIVE, PeerType::External, 64499, Some(5), secs(5)),
    (IBGP_DEFAULT, PeerType::Internal, LOCAL_AS, None, secs(0)),
    (IBGP_TEN, PeerType::Internal, LOCAL_AS, Some(10), secs(10)),
];

const P1: &str = "198.51.100.0/24";
const P2: &str = "203.0.113.0/24";
const NEXT_HOP: &str = "192.0.2.1";

/// How far past its due moment an UPDATE may reach the queue. The clock is
/// paused, so nothing but the daemon's own scheduling can add to it.
const SLACK: Duration = Duration::from_millis(10);

const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

struct AllReachable;

impl NextHopOracle for AllReachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// One UPDATE as a session queue received it.
#[derive(Debug, Clone)]
struct Seen {
    at: Instant,
    message: UpdateMessage,
}

/// What reached the peer's queue about `prefix`, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wire {
    /// Announced, with the first community it carried.
    Announce(u32),
    Withdraw,
}

/// A running event loop over a daemon with [`PEERS`] Established.
struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    seen: HashMap<IpAddr, Arc<Mutex<Vec<Seen>>>>,
    /// The moment the scenario starts; every time is reported from it.
    t0: Instant,
    /// Kept so the loop's event channel stays open.
    _events: tokio::sync::mpsc::Sender<(IpAddr, ironbgp_session::transport::SessionEvent)>,
}

impl Daemon {
    async fn start() -> Self {
        let (mut state, receivers) =
            make_state_configured(LOCAL_AS, &PEERS.map(|(ip, _, asn, ..)| (ip, asn)), |peer| {
                peer.advertisement_interval = PEERS
                    .iter()
                    .find(|(ip, ..)| *ip == peer.address)
                    .and_then(|(_, _, _, setting, _)| *setting);
            });
        state.set_oracles(AllReachable, AllReachable);
        let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
        for (ip, peer_type, asn, ..) in PEERS {
            let IpAddr::V4(id) = ip else { unreachable!() };
            state.on_established(ip, id, peer_type, asn, 90, &caps, None);
        }
        state.flush_pending();
        let state = Arc::new(RwLock::new(state));

        let mut seen = HashMap::new();
        for (ip, mut rx) in receivers {
            let log = Arc::new(Mutex::new(Vec::new()));
            seen.insert(ip, Arc::clone(&log));
            tokio::spawn(async move {
                while let Some(message) = rx.recv().await {
                    let at = Instant::now();
                    log.lock().unwrap().push(Seen { at, message });
                }
            });
        }
        let (events, event_rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            Arc::new(std::sync::Mutex::new(HashMap::new())),
            None,
        ));
        // Off the loop's start, so that a release on a 15 s tick counted from
        // it (the negative control) cannot coincide with an interval's end.
        tokio::time::sleep(secs(1)).await;
        for log in seen.values() {
            log.lock().unwrap().clear();
        }
        Self {
            state,
            seen,
            t0: Instant::now(),
            _events: events,
        }
    }

    /// Waits until `offset` after `t0`.
    async fn at(&self, offset: Duration) {
        tokio::time::sleep_until(self.t0 + offset).await;
    }

    async fn announce(&self, prefix: &str, community: u32) {
        let request = OriginateRouteRequest {
            prefix: prefix.to_owned(),
            next_hop: NEXT_HOP.to_owned(),
            origin: proto::Origin::Igp as i32,
            communities: vec![community],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: proto::NextHopRequirement::Unspecified as i32,
            expect_daemon_instance_id: None,
        };
        origination_service(Arc::clone(&self.state))
            .originate_route(Request::new(request))
            .await
            .expect("originated");
    }

    async fn withdraw(&self, prefix: &str) {
        origination_service(Arc::clone(&self.state))
            .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
                prefix: prefix.to_owned(),
                expect_daemon_instance_id: None,
            }))
            .await
            .expect("withdrawn");
    }

    /// What `peer`'s queue received about `prefix`, with the time from `t0`.
    fn wire(&self, peer: IpAddr, prefix: &str) -> Vec<(Duration, Wire)> {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        self.seen[&peer]
            .lock()
            .unwrap()
            .iter()
            .filter_map(|seen| {
                let at = seen.at.saturating_duration_since(self.t0);
                if seen.message.withdrawn.contains(&nlri) {
                    Some((at, Wire::Withdraw))
                } else if seen.message.announced.contains(&nlri) {
                    let community = seen.message.attributes.iter().find_map(|a| match a {
                        PathAttribute::Communities(c) => c.first().map(|c| c.as_u32()),
                        _ => None,
                    });
                    Some((at, Wire::Announce(community.unwrap_or(0))))
                } else {
                    None
                }
            })
            .collect()
    }
}

fn community(n: u32) -> u32 {
    (LOCAL_AS << 16) | n
}

/// `got` against `expected`, each time within [`SLACK`] after its expected
/// time and never before it. The message names the peer.
fn check(
    peer: IpAddr,
    got: &[(Duration, Wire)],
    expected: &[(Duration, Wire)],
) -> Result<(), String> {
    let kinds = |v: &[(Duration, Wire)]| v.iter().map(|(_, w)| w.clone()).collect::<Vec<_>>();
    if kinds(got) != kinds(expected) {
        return Err(format!("{peer}: sent {got:?}, expected {expected:?}"));
    }
    for ((at, wire), (due, _)) in got.iter().zip(expected) {
        if at < due || *at > *due + SLACK {
            return Err(format!(
                "{peer}: {wire:?} reached the session at {at:?}, expected at {due:?}"
            ));
        }
    }
    Ok(())
}

/// Every peer's verdict; the first failure, or `Ok`.
fn check_all(
    daemon: &Daemon,
    prefix: &str,
    expected: impl Fn(Duration) -> Vec<(Duration, Wire)>,
) -> Result<(), String> {
    let failures: Vec<String> = PEERS
        .iter()
        .filter_map(|&(peer, .., interval)| {
            check(peer, &daemon.wire(peer, prefix), &expected(interval)).err()
        })
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

// ── Scenarios ─────────────────────────────────────────────────────────────
//
// Each runs the daemon and returns its verdict, so that the tests and the
// negative controls judge the same run in the same way.

/// A route whose attributes change 1 s after its first announcement, and
/// twice more inside the interval.
///
/// Expected, for interval I: the first announcement at 0; then, when I > 0,
/// only the last route selected (community 4), at I, and when I = 0 each
/// change as it is made (1 s, 2 s, 3 s).
async fn changed_attributes() -> Result<(), String> {
    let daemon = Daemon::start().await;
    daemon.announce(P1, community(1)).await;
    for (offset, n) in [(1, 2), (2, 3), (3, 4)] {
        daemon.at(secs(offset)).await;
        daemon.announce(P1, community(n)).await;
    }
    // Past the 45 s tick from the loop's start (44 s from `t0`), so that the
    // tick control sees the late release rather than none.
    daemon.at(secs(60)).await;
    check_all(&daemon, P1, |interval| {
        let mut expected = vec![(secs(0), Wire::Announce(community(1)))];
        if interval.is_zero() {
            for (offset, n) in [(1, 2), (2, 3), (3, 4)] {
                expected.push((secs(offset), Wire::Announce(community(n))));
            }
        } else {
            expected.push((interval, Wire::Announce(community(4))));
        }
        expected
    })
}

/// Announce, withdraw 1 s later, announce again 1 s after that.
///
/// Expected for every interval: each at once (0, 1 s, 2 s). The withdrawal
/// and the announcement after it are the recorded deviations from §9.2.1.1.
async fn withdraw_then_announce() -> Result<(), String> {
    let daemon = Daemon::start().await;
    daemon.announce(P1, community(1)).await;
    daemon.at(secs(1)).await;
    daemon.withdraw(P1).await;
    daemon.at(secs(2)).await;
    daemon.announce(P1, community(2)).await;
    daemon.at(secs(40)).await;
    check_all(&daemon, P1, |_| {
        vec![
            (secs(0), Wire::Announce(community(1))),
            (secs(1), Wire::Withdraw),
            (secs(2), Wire::Announce(community(2))),
        ]
    })
}

/// A withdrawal 1 s after the announcement, inside every interval.
///
/// Expected for every interval: the withdrawal at 1 s.
async fn withdrawal_inside_the_interval() -> Result<(), String> {
    let daemon = Daemon::start().await;
    daemon.announce(P1, community(1)).await;
    daemon.at(secs(1)).await;
    daemon.withdraw(P1).await;
    daemon.at(secs(40)).await;
    check_all(&daemon, P1, |_| {
        vec![
            (secs(0), Wire::Announce(community(1))),
            (secs(1), Wire::Withdraw),
        ]
    })
}

/// A prefix never advertised before, announced while another prefix is
/// inside its interval.
///
/// Expected for every interval: at once, 1 s.
async fn new_prefix() -> Result<(), String> {
    let daemon = Daemon::start().await;
    daemon.announce(P1, community(1)).await;
    daemon.at(secs(1)).await;
    daemon.announce(P2, community(9)).await;
    daemon.at(secs(40)).await;
    check_all(&daemon, P2, |_| {
        vec![(secs(1), Wire::Announce(community(9)))]
    })
}

/// A change made through the management API late in an interval, when the
/// event loop is asleep with no MRAI wake-up: announce at 0.3 s, change at
/// 5.05 s (off the heartbeat's whole seconds).
///
/// Expected, for interval I: the change at 0.3 s + I if that is after
/// 5.05 s, else at 5.05 s. The loop's heartbeat comes at whole seconds from `t0`, so a
/// release left to it would come at 6 s for the 5 s peer, not 5.3 s.
async fn change_late_in_the_interval() -> Result<(), String> {
    let daemon = Daemon::start().await;
    daemon.at(Duration::from_millis(300)).await;
    daemon.announce(P1, community(1)).await;
    daemon.at(Duration::from_millis(5_050)).await;
    daemon.announce(P1, community(2)).await;
    daemon.at(secs(60)).await;
    check_all(&daemon, P1, |interval| {
        let first = Duration::from_millis(300);
        vec![
            (first, Wire::Announce(community(1))),
            (
                (first + interval).max(Duration::from_millis(5_050)),
                Wire::Announce(community(2)),
            ),
        ]
    })
}

/// [`change_late_in_the_interval`], with the change made by a re-evaluation
/// walk (#721 review): at 5.05 s every peer's export policy is set to give
/// the route a MED, as a management call does, so the walk's visit is the
/// change, and MRAI holds it (`MraiTracker::decide`).
///
/// Expected, for interval I: the changed route at 0.3 s + I if that is after
/// 5.05 s, else at 5.05 s. A walk's hold left to the heartbeat would go at
/// 6 s for the 5 s peer.
async fn reevaluation_late_in_the_interval() -> Result<(), String> {
    use ironbgp_policy::{
        Accept, ActionSequence, AnyCondition, DefaultAction, Policy, SetMed, Term,
    };
    use ironbgp_types::Med;
    let daemon = Daemon::start().await;
    daemon.at(Duration::from_millis(300)).await;
    daemon.announce(P1, community(1)).await;
    daemon.at(Duration::from_millis(5_050)).await;
    {
        let mut state = daemon.state.write().await;
        for (peer, ..) in PEERS {
            let mut policy = Policy::new(DefaultAction::Accept);
            policy.add_term(Term::new(
                AnyCondition,
                ActionSequence::new()
                    .then(SetMed::new(Med::new(70)))
                    .then(Accept),
            ));
            state.export_policies.insert(peer, policy);
        }
        state.reevaluate_all_exports();
    }
    daemon.at(secs(60)).await;
    check_all(&daemon, P1, |interval| {
        let first = Duration::from_millis(300);
        vec![
            (first, Wire::Announce(community(1))),
            (
                (first + interval).max(Duration::from_millis(5_050)),
                Wire::Announce(community(1)),
            ),
        ]
    })
}

#[tokio::test(start_paused = true)]
async fn a_reevaluation_late_in_the_interval_is_released_at_its_end() {
    reevaluation_late_in_the_interval().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_change_late_in_the_interval_is_released_at_its_end() {
    change_late_in_the_interval().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_changed_route_waits_exactly_its_peers_interval() {
    changed_attributes().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_and_the_announcement_after_it_are_not_held() {
    withdraw_then_announce().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_inside_the_interval_is_sent_at_once() {
    withdrawal_inside_the_interval().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_new_prefix_is_sent_at_once() {
    new_prefix().await.unwrap();
}

// ── Negative controls ─────────────────────────────────────────────────────
//
// Each switches on a defect (`daemon::mutants`, read on this thread: the
// runtime is current-thread, so the event loop and the gRPC handlers run on
// it) and asserts the failure it must cause, on the peer it must cause it.

/// The setting ignored: every peer gets the default, none, so the peers set
/// to 30, 5 and 10 s are sent each change at once; the peers with none are
/// not affected.
#[tokio::test(start_paused = true)]
async fn control_the_setting_ignored_is_caught() {
    let _on = mutants::activate(Mutant::MraiIntervalIgnored);
    let why = changed_attributes().await.expect_err("caught");
    for peer in [EBGP_THIRTY, EBGP_FIVE, IBGP_TEN] {
        assert!(why.contains(&format!("{peer}: sent")), "{peer}: {why}");
    }
    for peer in [EBGP_DEFAULT, EBGP_OFF, IBGP_DEFAULT] {
        assert!(!why.contains(&format!("{peer}:")), "{peer}: {why}");
    }
}

/// The 15 s tick put back. Ticks fall at 15 s, 30 s and 45 s from the loop's
/// start, which is 1 s before `t0`: the 30 s hold ends at 30 s and is
/// released at 44 s, the 5 s and 10 s holds at 14 s.
#[tokio::test(start_paused = true)]
async fn control_the_release_tick_is_caught() {
    let _on = mutants::activate(Mutant::MraiReleasedOnTick);
    let why = changed_attributes().await.expect_err("caught");
    for (peer, due) in [(EBGP_THIRTY, 30), (EBGP_FIVE, 5), (IBGP_TEN, 10)] {
        let late = if due == 30 { 44 } else { 14 };
        let line = format!(
            "{peer}: Announce({}) reached the session at {late}s, expected at {due}s",
            community(4)
        );
        assert!(why.contains(&line), "{line}\n{why}");
    }
    // The scenarios that hold nothing are not affected.
    withdraw_then_announce().await.unwrap();
    new_prefix().await.unwrap();
}

/// The loop not woken for a hold made by a management call: the 5 s peer's
/// release waits for the heartbeat at 6 s.
#[tokio::test(start_paused = true)]
async fn control_an_unwoken_loop_is_caught() {
    let _on = mutants::activate(Mutant::MraiLoopNotWoken);
    let why = change_late_in_the_interval().await.expect_err("caught");
    let line = format!(
        "{EBGP_FIVE}: Announce({}) reached the session at 6s, expected at 5.3s",
        community(2)
    );
    assert_eq!(why, line);
}

/// The loop not woken for a hold a re-evaluation walk made: the 5 s peer's
/// release waits for the heartbeat at 6 s.
#[tokio::test(start_paused = true)]
async fn control_an_unwoken_loop_after_a_walk_is_caught() {
    let _on = mutants::activate(Mutant::MraiLoopNotWoken);
    let why = reevaluation_late_in_the_interval()
        .await
        .expect_err("caught");
    let line = format!(
        "{EBGP_FIVE}: Announce({}) reached the session at 6s, expected at 5.3s",
        community(1)
    );
    assert_eq!(why, line);
}

/// Withdrawals held back by the interval: the withdrawal reaches each peer
/// with a non-zero interval at its end, not at 1 s.
#[tokio::test(start_paused = true)]
async fn control_held_withdrawals_are_caught() {
    let _on = mutants::activate(Mutant::MraiHoldsWithdrawals);
    let why = withdrawal_inside_the_interval().await.expect_err("caught");
    for peer in [EBGP_THIRTY, EBGP_FIVE, IBGP_TEN] {
        assert!(why.contains(&format!("{peer}: Withdraw")), "{peer}: {why}");
    }
    for peer in [EBGP_DEFAULT, EBGP_OFF, IBGP_DEFAULT] {
        assert!(!why.contains(&format!("{peer}:")), "{peer}: {why}");
    }
}

// ── Signals ───────────────────────────────────────────────────────────────

/// `ironbgpd_bgp_mrai_held_total{peer}` and `ironbgpd_bgp_mrai_hold_seconds{peer}`
/// for each peer, after the changed-attributes scenario.
async fn hold_signals() -> HashMap<IpAddr, (Option<u64>, Vec<f64>)> {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    {
        // Thread-local, and the runtime is current-thread: the event loop and
        // the gRPC handlers record into it.
        let _guard = metrics::set_default_local_recorder(&recorder);
        let _ = changed_attributes().await;
    }
    let mut out: HashMap<IpAddr, (Option<u64>, Vec<f64>)> = HashMap::new();
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        let key = key.key();
        let Some(peer) = key
            .labels()
            .find(|l| l.key() == "peer")
            .and_then(|l| l.value().parse().ok())
        else {
            continue;
        };
        let entry = out.entry(peer).or_default();
        match (key.name(), value) {
            ("ironbgpd_bgp_mrai_held_total", DebugValue::Counter(n)) => entry.0 = Some(n),
            ("ironbgpd_bgp_mrai_hold_seconds", DebugValue::Histogram(v)) => {
                entry.1 = v.iter().map(|f| f.into_inner()).collect();
            }
            _ => {}
        }
    }
    out
}

/// Three changes inside an interval are one held destination; it is held
/// from the first change (1 s) to its release (the interval's end), so for
/// interval I one sample of I − 1 s. A peer with no interval holds nothing
/// and has no series.
#[tokio::test(start_paused = true)]
async fn each_held_destination_is_counted_with_its_wait() {
    let signals = hold_signals().await;
    for (peer, .., interval) in PEERS {
        let (held, waits) = signals.get(&peer).cloned().unwrap_or_default();
        if interval.is_zero() {
            assert_eq!((held, waits.as_slice()), (None, &[][..]), "{peer}");
        } else {
            let wait = interval.saturating_sub(secs(1)).as_secs_f64();
            assert_eq!(held, Some(1), "{peer}");
            assert_eq!(waits.len(), 1, "{peer}: {waits:?}");
            assert!(
                (waits[0] - wait).abs() < SLACK.as_secs_f64(),
                "{peer}: {waits:?}"
            );
        }
    }
}

/// With the setting ignored, the peer set to 30 s holds nothing and has no
/// series: the signal moves with the defect.
#[tokio::test(start_paused = true)]
async fn control_the_setting_ignored_moves_the_hold_signals() {
    let _on = mutants::activate(Mutant::MraiIntervalIgnored);
    let signals = hold_signals().await;
    let (held, waits) = signals.get(&EBGP_THIRTY).cloned().unwrap_or_default();
    assert_eq!((held, waits.as_slice()), (None, &[][..]));
}

// ── A cancelled hold ──────────────────────────────────────────────────────

/// A change held back, then withdrawn inside the interval, cancels the hold:
/// the withdrawal goes at once and nothing follows it. The loop's next
/// wake-up was set for the cancelled hold; when it comes it must find
/// nothing to release and move on, not wake again at once forever.
///
/// A loop that spun would keep the paused clock from moving, so the scenario
/// would never finish: it runs on a thread of its own and is given far more
/// real time than its few milliseconds of work need.
#[test]
fn a_cancelled_hold_releases_nothing_and_the_loop_sleeps_again() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let verdict = runtime.block_on(async {
            let daemon = Daemon::start().await;
            daemon.announce(P1, community(1)).await;
            daemon.at(secs(1)).await;
            daemon.announce(P1, community(2)).await;
            daemon.at(secs(2)).await;
            daemon.withdraw(P1).await;
            daemon.at(secs(120)).await;
            check_all(&daemon, P1, |interval| {
                let mut expected = vec![(secs(0), Wire::Announce(community(1)))];
                if interval.is_zero() {
                    expected.push((secs(1), Wire::Announce(community(2))));
                }
                expected.push((secs(2), Wire::Withdraw));
                expected
            })
        });
        let _ = done.send(verdict);
    });
    let verdict = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the scenario did not finish: the event loop never let the clock move");
    verdict.unwrap();
}

// ── A peer added at run time ──────────────────────────────────────────────

/// A peer added with `AddPeer` gets its own setting, and a peer added again
/// at the same address without one gets the default, not the setting of the
/// peer it replaces.
///
/// Expected: set to 30, a change 1 s after the first announcement is held
/// (one announcement by 1 s); unset, none, so it is sent at once (two); set
/// to 30 again, held (one).
#[tokio::test(start_paused = true)]
async fn a_peer_added_at_run_time_gets_its_own_setting() {
    const ADDED: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
    let (mut state, _) = make_state_configured(LOCAL_AS, &[], |_| {});
    state.set_oracles(AllReachable, AllReachable);
    let state = Arc::new(RwLock::new(state));
    let daemon = |state: &Arc<RwLock<DaemonState>>| Daemon {
        state: Arc::clone(state),
        seen: HashMap::new(),
        t0: Instant::now(),
        _events: tokio::sync::mpsc::channel(1).0,
    };
    for (setting, expected) in [
        ("advertisement_interval = 30\n", 1),
        ("", 2),
        ("advertisement_interval = 30\n", 1),
    ] {
        let peer: crate::config::PeerConfig = toml::from_str(&format!(
            "address = \"{ADDED}\"\nremote_as = 64500\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n{setting}"
        ))
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        {
            let mut s = state.write().await;
            s.remove_peer(ADDED);
            assert!(s.add_peer(&peer, tx));
            let IpAddr::V4(id) = ADDED else {
                unreachable!()
            };
            let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
            s.on_established(ADDED, id, PeerType::External, 64500, 90, &caps, None);
            s.flush_pending();
        }
        let d = daemon(&state);
        d.announce(P1, community(1)).await;
        tokio::time::sleep(secs(1)).await;
        d.announce(P1, community(2)).await;
        state.write().await.flush_pending();
        let announcements = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|m| !m.announced.is_empty())
            .count();
        assert_eq!(announcements, expected, "{setting:?}");
        d.withdraw(P1).await;
    }
}

// ── Any schedule ──────────────────────────────────────────────────────────

/// One change the controller makes to [`P1`], at a time from `t0`.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// Announce with community `n`.
    Announce(u32),
    Withdraw,
}

/// What a peer with `interval` must be sent for `ops`, from RFC 4271
/// §9.2.1.1 and the recorded deviations, written without the daemon's code:
///
/// - an announcement goes at once unless an announcement went to the peer
///   less than `interval` ago; then it is held, and at the end of the
///   interval the route selected then goes, if it is not what the peer has;
/// - a withdrawal goes at once, if the peer has the route, ends the interval
///   and drops a held announcement.
///
/// Also returns each moment a hold ended, sent or not.
fn model(ops: &[(Duration, Op)], interval: Duration) -> (Vec<(Duration, Wire)>, Vec<Duration>) {
    struct Peer {
        wire: Vec<(Duration, Wire)>,
        ends: Vec<Duration>,
        /// What the peer holds.
        has: Option<u32>,
        /// What the daemon would send.
        selected: Option<u32>,
        last_announced: Option<Duration>,
        held: bool,
    }
    impl Peer {
        fn release_until(&mut self, until: Duration, interval: Duration) {
            if let (true, Some(sent)) = (self.held, self.last_announced) {
                let end = sent + interval;
                if end <= until {
                    self.held = false;
                    self.ends.push(end);
                    if let Some(c) = self.selected.filter(|c| Some(*c) != self.has) {
                        self.wire.push((end, Wire::Announce(c)));
                        self.has = Some(c);
                        self.last_announced = Some(end);
                    }
                }
            }
        }
    }
    let mut peer = Peer {
        wire: Vec::new(),
        ends: Vec::new(),
        has: None,
        selected: None,
        last_announced: None,
        held: false,
    };
    for &(at, op) in ops {
        peer.release_until(at, interval);
        match op {
            Op::Announce(c) => {
                peer.selected = Some(c);
                let inside = peer.last_announced.is_some_and(|sent| at < sent + interval);
                if inside {
                    peer.held = true;
                } else if peer.has != Some(c) {
                    peer.wire.push((at, Wire::Announce(c)));
                    peer.has = Some(c);
                    peer.last_announced = Some(at);
                }
            }
            Op::Withdraw => {
                peer.selected = None;
                peer.held = false;
                if peer.has.take().is_some() {
                    peer.wire.push((at, Wire::Withdraw));
                }
                peer.last_announced = None;
            }
        }
    }
    peer.release_until(Duration::MAX, interval);
    (peer.wire, peer.ends)
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    /// For any schedule of announcements (four distinct routes) and
    /// withdrawals over a minute, each peer is sent what the model says, when
    /// it says.
    #[test]
    fn any_schedule_reaches_each_peer_as_the_rfc_says(
        steps in proptest::collection::vec(
            (
                1u64..8_000,
                proptest::prop_oneof![
                    4 => proptest::strategy::Strategy::prop_map(1u32..=4, Op::Announce),
                    1 => proptest::strategy::Just(Op::Withdraw),
                ],
            ),
            1..12,
        )
    ) {
        // Gaps in milliseconds, so that holds end between operations.
        let mut at = Duration::ZERO;
        let mut ops = Vec::new();
        let mut announced = false;
        for (gap, op) in steps {
            at += Duration::from_millis(gap);
            // A withdrawal only of a route that is there.
            let op = match op {
                Op::Withdraw if !announced => continue,
                Op::Withdraw => {
                    announced = false;
                    Op::Withdraw
                }
                Op::Announce(n) => {
                    announced = true;
                    Op::Announce(community(n))
                }
            };
            ops.push((at, op));
        }
        // An operation at the very moment a hold ends has no one order
        // (release first, or the operation first): leave those out.
        let ends: Vec<Duration> =
            PEERS.iter().flat_map(|&(.., interval)| model(&ops, interval).1).collect();
        proptest::prop_assume!(ops.iter().all(|(t, _)| !ends.contains(t)));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let verdict = runtime.block_on(async {
            let daemon = Daemon::start().await;
            for &(offset, op) in &ops {
                daemon.at(offset).await;
                match op {
                    Op::Announce(c) => daemon.announce(P1, c).await,
                    Op::Withdraw => daemon.withdraw(P1).await,
                }
            }
            daemon.at(at + secs(31)).await;
            check_all(&daemon, P1, |interval| model(&ops, interval).0)
        });
        proptest::prop_assert!(verdict.is_ok(), "{ops:?}\n{}", verdict.unwrap_err());
    }
}
