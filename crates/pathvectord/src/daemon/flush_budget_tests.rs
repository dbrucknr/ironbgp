// daemon/flush_budget_tests.rs — an event batch's flush pumps for one hold's
// budget, however many sessions it pumps (#107, ADR-071).
//
// A flush (`flush_pending`) ends every write that can change the Loc-RIB.
// It pumps each session with decisions buffered. Each pump had a hold's
// budget of its own, so a change to a table exported to eight peers pumped
// for eight budgets in one hold. Now they share one, and a session the budget
// does not reach is given a turn of its own (`ask_for_turn`).
//
// The bound is checked on the count side of the budget (`HoldLimits`, time
// out of reach), which is deterministic: what a flush sends, summed over the
// sessions, is at most one budget of prefixes and an UPDATE's worth past it
// (a pump stops at the first UPDATE boundary past its budget). Then the
// sessions are given their turns, and each must end up holding every route
// (RFC 4271 §9.2: a change in the Loc-RIB is advertised to every peer whose
// export policy accepts it): no session is left behind by the shared budget.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use pathvector_rib::RouteBuilder;
use pathvector_session::message::UpdateMessage;
use pathvector_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::DaemonState;
use super::mutants::{self, Mutant};
use super::outbound_queue::HoldLimits;
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEERS: u8 = 8;
/// The count side of a hold's budget, here.
const BUDGET: usize = 1_000;
/// Routes originated in one call, so one flush: three budgets' worth.
const ROUTES: u32 = 3_000;
/// The most /24s one UPDATE of these attributes carries in 4,096 octets.
const PER_UPDATE: usize = 1_100;

fn peer(i: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 1, i + 1))
}

fn route(i: u32) -> pathvector_rib::Route<Ipv4Addr> {
    RouteBuilder::new(
        Nlri::new(Ipv4Addr::from(0x0b00_0000 + (i << 8)), 24).unwrap(),
        Origin::Igp,
        AsPath::from_sequence(vec![]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
    .peer_type(PeerType::Local)
    .build()
}

type Receivers = Vec<mpsc::Receiver<UpdateMessage>>;

/// Eight iBGP sessions, Established over an empty table, with room for every
/// UPDATE the test makes.
fn eight_sessions() -> (DaemonState, Receivers) {
    let mut toml = format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n");
    for i in 0..PEERS {
        write!(
            toml,
            "[[peers]]\naddress = \"{}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n",
            peer(i)
        )
        .unwrap();
    }
    let cfg: config::Config = toml::from_str(&toml).unwrap();
    let mut senders = HashMap::new();
    let mut receivers = Vec::new();
    for i in 0..PEERS {
        let (tx, rx) = mpsc::channel(1_024);
        senders.insert(peer(i), tx);
        receivers.push(rx);
    }
    let mut state = DaemonState::new(
        LOCAL_AS,
        LOCAL_ID,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    );
    state.hold_limits = HoldLimits {
        prefixes: BUDGET,
        time: Duration::from_secs(3_600),
    };
    for i in 0..PEERS {
        let IpAddr::V4(id) = peer(i) else {
            unreachable!()
        };
        state.on_established(peer(i), id, PeerType::Internal, LOCAL_AS, 90, &[], None);
    }
    turns(&mut state);
    for rx in &mut receivers {
        while rx.try_recv().is_ok() {}
    }
    (state, receivers)
}

/// Gives every session that asked for a turn its turn, until none asks.
fn turns(state: &mut DaemonState) {
    for _ in 0..1_000 {
        let requests = state.room.take();
        if requests.is_empty() {
            return;
        }
        for request in requests {
            state.on_room(request.peer, request.generation);
        }
    }
    panic!("sessions still asking for turns after 1,000 rounds");
}

/// The prefixes announced to each session so far.
fn received(receivers: &mut Receivers, held: &mut [HashSet<Nlri<Ipv4Addr>>]) -> usize {
    let mut sent = 0;
    for (rx, held) in receivers.iter_mut().zip(held.iter_mut()) {
        while let Ok(update) = rx.try_recv() {
            sent += update.announced.len();
            held.extend(update.announced);
        }
    }
    sent
}

/// What one flush sent, summed over the sessions; panics unless every
/// session ends up holding every route.
fn one_flush() -> usize {
    let (mut state, mut receivers) = eight_sessions();
    let mut held = vec![HashSet::new(); usize::from(PEERS)];
    // One write, so one flush.
    state.originate_routes((0..ROUTES).map(route).collect());
    let in_flush = received(&mut receivers, &mut held);
    turns(&mut state);
    received(&mut receivers, &mut held);
    for (i, held) in held.iter().enumerate() {
        assert_eq!(
            held.len(),
            ROUTES as usize,
            "session {i} was left without routes"
        );
    }
    in_flush
}

#[test]
fn a_flush_pumps_for_one_budget_whatever_the_number_of_sessions() {
    let sent = one_flush();
    assert!(sent > 0, "precondition: the flush sent something");
    assert!(
        sent <= BUDGET + PER_UPDATE,
        "one flush sent {sent} prefixes to {PEERS} sessions; one budget is {BUDGET}"
    );
}

/// Negative control: with a budget for each session, the same flush sends
/// several budgets' worth, and the check above fails.
#[test]
fn the_flush_check_fails_with_a_budget_per_session() {
    let _m = mutants::activate(Mutant::FlushBudgetPerPeer);
    let sent = one_flush();
    assert!(sent > BUDGET + PER_UPDATE, "{sent}");
}
