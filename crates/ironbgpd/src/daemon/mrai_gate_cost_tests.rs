// daemon/mrai_gate_cost_tests.rs — the counted cost of the MRAI gate (#509).
//
// RFC 4271 §9.2.1.1 (no later RFC amends this clause; see
// `mrai_flush_tests.rs` for the list checked):
//
//   "Two UPDATE messages sent by a BGP speaker to a peer that advertise
//    feasible routes and/or withdrawal of unfeasible routes to some common
//    set of destinations MUST be separated by at least
//    MinRouteAdvertisementIntervalTimer."
//
// The gate (`MraiTracker::gate`) therefore needs, per destination and eBGP
// peer, one thing: when the destination was last announced. It needs it only
// when the diff announces something (to hold the announcement inside the
// interval, or to stamp it), and it forgets it when the diff withdraws (a
// withdrawal is not held: `RFC.md` §9.2.1.1). A held announcement puts back
// the route the peer has, which is the route the diff just replaced, so the
// gate has no reason to read the Adj-RIB-Out.
//
// Hence the bound, per destination and eBGP peer: **one** search of the
// stamps for an announcement or a withdrawal (a new destination is stored
// where the search found nothing, without a second search), **none** for a
// diff that changes nothing, and **no** copy of a route read out of the
// Adj-RIB-Out. Releasing a held announcement adds one search, outside the
// gate: `take_ready` reads the stamp to see that the interval has ended.
// Every search the stamps make is counted (`route::Stamps`), so a second
// one cannot hide.
// Until #509 the gate looked the stamp up ahead of every diff, again to
// stamp an announcement, and copied the Adj-RIB-Out's route ahead of every
// diff inside the interval: at 1M originated /32s withdrawn inside the
// interval, about half the withdrawal's CPU (the profile is in the PR).
//
// Every step also checks what the peers are sent, so the counts cannot pass
// by sending something else. The iBGP peer is outside MRAI and costs the gate
// nothing.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use super::mrai::MraiInstant as Instant;

use ironbgp_rib::{Route, RouteBuilder};
use ironbgp_session::message::{Capability, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Med, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::mrai::gate_costs;
use super::mutants::{self, Mutant};
use super::{DaemonState, MRAI};
use crate::daemon::tests::make_state;

const LOCAL_AS: u32 = 65001;
/// eBGP: MRAI applies.
const EBGP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
/// iBGP: MRAI does not apply (`propagate_to_all_peers`).
const IBGP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);

/// Destinations per step: few enough that one UPDATE carries them all.
const N: usize = 100;

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

fn established() -> (DaemonState, Receivers) {
    let (mut state, mut receivers) = make_state(
        LOCAL_AS,
        &[(IpAddr::V4(EBGP), 65003), (IpAddr::V4(IBGP), LOCAL_AS)],
    );
    // RFC 4271 §10's suggested 30 s: the default is none (ADR-091).
    state.set_advertisement_interval(IpAddr::V4(EBGP), 30);
    let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
    state.on_established(
        IpAddr::V4(EBGP),
        EBGP,
        PeerType::External,
        65003,
        90,
        &caps,
        None,
    );
    state.on_established(
        IpAddr::V4(IBGP),
        IBGP,
        PeerType::Internal,
        LOCAL_AS,
        90,
        &caps,
        None,
    );
    state.flush_pending();
    for rx in receivers.values_mut() {
        while rx.try_recv().is_ok() {}
    }
    (state, receivers)
}

fn nlri(i: usize) -> Nlri<Ipv4Addr> {
    let i = u8::try_from(i).expect("fewer than 256 destinations");
    Nlri::new(Ipv4Addr::new(203, 0, 113, i), 32).expect("a /32")
}

fn nlris() -> Vec<Nlri<Ipv4Addr>> {
    (0..N).map(nlri).collect()
}

/// `N` originated /32s, `med` telling one version from the next.
fn routes(med: u32) -> Vec<Route<Ipv4Addr>> {
    (0..N)
        .map(|i| {
            RouteBuilder::new(nlri(i), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
                .med(Med::new(med))
                .peer_type(PeerType::Local)
                .build()
        })
        .collect()
}

/// What `peer` was sent since the last call: (announced, withdrawn).
fn sent(state: &mut DaemonState, receivers: &mut Receivers, peer: Ipv4Addr) -> (usize, usize) {
    state.flush_pending();
    let rx = receivers.get_mut(&IpAddr::V4(peer)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).fold((0, 0), |(a, w), u| {
        (a + u.announced.len(), w + u.withdrawn.len())
    })
}

/// The MED of every route the eBGP peer's Adj-RIB-Out holds, deduplicated.
fn held_meds(state: &DaemonState) -> Vec<Option<u32>> {
    let out = &state.adj_ribs_out[&IpAddr::V4(EBGP)];
    let mut meds: Vec<_> = nlris()
        .iter()
        .map(|n| out.get(n).map(|r| r.med.map_or(0, Med::as_u32)))
        .collect();
    meds.dedup();
    meds
}

/// The gate's counts for each step, `(stamp searches, Adj-RIB-Out reads)`,
/// after checking what each step sent.
fn steps() -> Vec<(&'static str, (usize, usize))> {
    let (mut state, mut rx) = established();
    let mut costs = Vec::new();
    gate_costs::take();

    // New destinations: an announcement each, to both peers.
    state.originate_routes(routes(1));
    assert_eq!(sent(&mut state, &mut rx, EBGP), (N, 0), "new: eBGP");
    assert_eq!(sent(&mut state, &mut rx, IBGP), (N, 0), "new: iBGP");
    costs.push(("new", gate_costs::take()));

    // The same routes again: nothing changes for either peer (§9.2).
    state.originate_routes(routes(1));
    assert_eq!(sent(&mut state, &mut rx, EBGP), (0, 0), "same: eBGP");
    assert_eq!(sent(&mut state, &mut rx, IBGP), (0, 0), "same: iBGP");
    costs.push(("same", gate_costs::take()));

    // New attributes inside the interval: held for eBGP, with the route the
    // peer has put back; sent at once to iBGP.
    state.originate_routes(routes(2));
    assert_eq!(sent(&mut state, &mut rx, EBGP), (0, 0), "held: eBGP");
    assert_eq!(sent(&mut state, &mut rx, IBGP), (N, 0), "held: iBGP");
    assert_eq!(held_meds(&state), [Some(1)], "held: what the peer has");
    let peer = IpAddr::V4(EBGP);
    assert!(nlris().iter().all(|n| state.mrai.is_pending(peer, n)));
    costs.push(("held", gate_costs::take()));

    // The interval ends: the held announcements go out (§9.2.1.1 "the last
    // route selected SHALL be advertised").
    let past = Instant::now()
        .checked_sub(MRAI + Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    state.mrai.backdate_peer(peer, past);
    state.flush_mrai_pending();
    assert_eq!(sent(&mut state, &mut rx, EBGP), (N, 0), "released: eBGP");
    assert_eq!(held_meds(&state), [Some(2)], "released: what the peer has");
    assert!(!state.mrai.has_pending());
    costs.push(("released", gate_costs::take()));

    // Withdrawn inside the new interval: not held (`RFC.md` §9.2.1.1).
    state.withdraw_originated_routes(&nlris());
    assert_eq!(sent(&mut state, &mut rx, EBGP), (0, N), "withdrawn: eBGP");
    assert_eq!(sent(&mut state, &mut rx, IBGP), (0, N), "withdrawn: iBGP");
    assert_eq!(held_meds(&state), [None], "withdrawn: what the peer has");
    costs.push(("withdrawn", gate_costs::take()));
    costs
}

/// The bound: one stamp search per announcement or withdrawal toward the
/// eBGP peer, and one more for each announcement sent, where its stamp is
/// taken (`MraiTracker::sent`, #180); none for a diff that changes nothing,
/// and no Adj-RIB-Out read. "held" and "released" are announcements (held,
/// then sent); `take_ready` reads a hold's end from the hold, not the stamps
/// (#576).
const BOUND: [(&str, (usize, usize)); 5] = [
    ("new", (2 * N, 0)),
    ("same", (0, 0)),
    ("held", (N, 0)),
    ("released", (2 * N, 0)),
    ("withdrawn", (N, 0)),
];

#[test]
fn the_mrai_gate_looks_a_destination_up_once_per_change_and_reads_no_route() {
    assert_eq!(steps(), BOUND);
}

/// Negative control: the gate as before #509 (`Mutant::MraiReadsFirst`)
/// fails every step, each by the work the PR removed, and sends the same.
#[test]
fn the_mrai_gate_cost_check_fails_when_the_gate_reads_first() {
    let _mutant = mutants::activate(Mutant::MraiReadsFirst);
    let counted = steps();
    let expected = [
        // A search ahead of the diff, and another to stamp (`insert`
        // searches before it stores). Ahead of the first destination the
        // peer has no stamps to search. And the stamp at the send.
        ("new", (3 * N - 1, 0)),
        // A search and, inside the interval, a read, for nothing.
        ("same", (N, N)),
        ("held", (N, N)),
        // Outside the interval: a search ahead, another to stamp, and the
        // stamp at the send.
        ("released", (3 * N, 0)),
        // A search and a read ahead, and another search to forget the stamp.
        ("withdrawn", (2 * N, N)),
    ];
    assert_eq!(counted, expected);
    for ((step, got), (_, bound)) in counted.iter().zip(BOUND) {
        assert_ne!(*got, bound, "{step}: the control must fail this step");
    }
}

// ── The same behaviour as before #509 ────────────────────────────────────────
//
// The gate now restores a held announcement from the route the diff replaced,
// where it used to restore a copy read before the diff. A random sequence of
// originations, withdrawals and interval ends must send the eBGP peer the
// same UPDATEs, leave the same Adj-RIB-Out and the same held destinations,
// with the gate as it is and as it was (`Mutant::MraiReadsFirst`, the old
// code kept for the control above).

#[derive(Debug, Clone)]
enum Op {
    /// Originate the destinations in the mask, with this MED.
    Originate(u8, u32),
    /// Withdraw the destinations in the mask.
    Withdraw(u8),
    /// The eBGP peer's interval ends for every destination.
    Expire,
}

fn op() -> impl proptest::strategy::Strategy<Value = Op> {
    use proptest::prelude::*;
    prop_oneof![
        3 => (1_u8..16, 1_u32..4).prop_map(|(mask, med)| Op::Originate(mask, med)),
        2 => (1_u8..16).prop_map(Op::Withdraw),
        1 => Just(Op::Expire),
    ]
}

/// What one op sent the eBGP peer: each destination announced, with the
/// attributes it was announced with, and each withdrawn, in prefix order.
/// The order within a step is not compared: destinations released at the end
/// of an interval come out of a hash set, in an order that differs from one
/// run to the next with either gate.
type Sent = (Vec<(String, String)>, Vec<String>);

/// After each op: what the eBGP peer was sent, what its Adj-RIB-Out holds
/// for the four destinations, and which are held.
type Observed = Vec<(Sent, Vec<Option<Route<Ipv4Addr>>>, Vec<bool>)>;

fn run(ops: &[Op]) -> Observed {
    let (mut state, mut rx) = established();
    let peer = IpAddr::V4(EBGP);
    let pick = |mask: u8| (0..4).filter(move |i| mask & (1 << i) != 0);
    let mut observed = Vec::new();
    for op in ops {
        match *op {
            Op::Originate(mask, med) => state.originate_routes(
                pick(mask)
                    .map(|i| {
                        RouteBuilder::new(nlri(i), Origin::Igp, AsPath::new())
                            .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
                            .med(Med::new(med))
                            .peer_type(PeerType::Local)
                            .build()
                    })
                    .collect(),
            ),
            Op::Withdraw(mask) => {
                state.withdraw_originated_routes(&pick(mask).map(nlri).collect::<Vec<_>>());
            }
            Op::Expire => {
                let past = Instant::now()
                    .checked_sub(MRAI + Duration::from_secs(1))
                    .expect("monotonic clock far enough from its epoch");
                state.mrai.backdate_peer(peer, past);
                state.flush_mrai_pending();
            }
        }
        state.flush_pending();
        let ebgp = rx.get_mut(&peer).unwrap();
        let mut sent: Sent = (Vec::new(), Vec::new());
        for update in std::iter::from_fn(|| ebgp.try_recv().ok()) {
            let attributes = format!("{:?}", update.attributes);
            for n in update.announced {
                sent.0.push((n.to_string(), attributes.clone()));
            }
            sent.1
                .extend(update.withdrawn.iter().map(ToString::to_string));
        }
        sent.0.sort();
        sent.1.sort();
        while rx.get_mut(&IpAddr::V4(IBGP)).unwrap().try_recv().is_ok() {}
        let out = &state.adj_ribs_out[&peer];
        // `received_at` is when the route was built, to the second: two runs
        // may straddle a second (TESTING.md lesson 3). Every other
        // field is compared.
        let held = (0..4)
            .map(|i| {
                out.get(&nlri(i)).map(|mut route| {
                    route.received_at = 0;
                    route
                })
            })
            .collect();
        let pending = (0..4)
            .map(|i| state.mrai.is_pending(peer, &nlri(i)))
            .collect();
        observed.push((sent, held, pending));
    }
    observed
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    #[test]
    fn the_gate_behaves_as_before_509(ops in proptest::collection::vec(op(), 1..40)) {
        let now = run(&ops);
        let before = {
            let _mutant = mutants::activate(Mutant::MraiReadsFirst);
            run(&ops)
        };
        for (i, (now, before)) in now.iter().zip(&before).enumerate() {
            proptest::prop_assert_eq!(now, before, "after op {} of {:?}", i, ops);
        }
    }
}
