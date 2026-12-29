//! A change goes to every peer that can take it before the pump does anything
//! older, and what nobody is owed is not kept (audit of 2026-12-29).
//!
//! The expectations are not the pump's: RFC 4271 §9.2 has each change
//! advertised, ADR-082 has a single one go ahead of what is pending, and
//! RFC 4271 §4.3 with §4.1 gives how many prefixes an UPDATE holds.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use ironbgp_session::message::UpdateMessage;
use ironbgp_types::{Nlri, PeerType};
use tokio::sync::{RwLock, mpsc};

use super::DaemonState;
use super::origination::Class;
use super::outbound_queue::HoldLimits;
use super::urgent_tests::Net;
use crate::config;
use crate::grpc::batch::{Holds, apply_in_holds};
use crate::management::Lifecycle;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

fn host(i: u32) -> String {
    format!("{}/32", Ipv4Addr::from(0xc612_0000 + i))
}

fn announces(update: &UpdateMessage, prefix: &str) -> bool {
    let prefix: Nlri<Ipv4Addr> = prefix.parse().unwrap();
    update.announced.contains(&prefix)
}

/// Prefixes announced and withdrawn again while the peer takes nothing are
/// owed to nobody, and take no room.
#[test]
fn what_came_and_went_unsent_is_not_pending() {
    let mut net = Net::new(1, &[]);
    // The session's queue is full, of one route.
    net.originate(Class::Ordinary, &[("203.0.113.1/32", 1)]);
    net.originate(Class::Ordinary, &[("203.0.113.2/32", 2)]);
    let before = net.pending_v4();
    for i in 0..1_000 {
        net.originate(Class::Ordinary, &[(&host(i), 1)]);
        net.withdraw(Class::Ordinary, &host(i));
    }
    assert_eq!(net.pending_v4(), before);
}

/// ADR-082: a single change is in the first UPDATE after the room it finds, not
/// behind the backlog that was there.
#[test]
fn a_single_change_takes_the_room_it_finds() {
    let mut net = Net::idle(1, &[]);
    // A backlog, each with a MED of its own, so an UPDATE of its own.
    let names: Vec<_> = (0..50).map(host).collect();
    let backlog: Vec<_> = names.iter().map(String::as_str).zip(1..).collect();
    net.originate(Class::Ordinary, &backlog);
    // The peer makes room, and the change comes before the pump's turn.
    net.take().expect("the first of the backlog");
    net.state
        .originate_route(Net::route_v4("203.0.113.9/32", 7));
    assert_eq!(net.take().expect("one goes").prefix(), "203.0.113.9/32");
}

fn peer(i: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 1, i)
}

/// Two sessions: peer 2 idle, and peer 1, first in address order, in the
/// middle of its initial update, with room for all of it.
fn one_resending_and_one_idle() -> (DaemonState, mpsc::Receiver<UpdateMessage>) {
    let mut toml = format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n");
    let mut senders = HashMap::new();
    let mut receivers = Vec::new();
    for i in [1, 2] {
        toml += &format!(
            "[[peers]]\naddress = \"{}\"\nremote_as = {LOCAL_AS}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n",
            peer(i)
        );
        let (tx, rx) = mpsc::channel(4_096);
        senders.insert(IpAddr::V4(peer(i)), tx);
        receivers.push(rx);
    }
    let cfg: config::Config = toml::from_str(&toml).unwrap();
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
        prefixes: 100,
        time: Duration::from_secs(3_600),
    };
    state.originate_routes((0..5_000).map(|i| Net::route_v4(&host(i), 1)).collect());
    let up = |state: &mut DaemonState, i| {
        let id = peer(i);
        state.on_established(id.into(), id, PeerType::Internal, LOCAL_AS, 90, &[], None);
    };
    up(&mut state, 2);
    loop {
        let requests = state.room.take();
        if requests.is_empty() {
            break;
        }
        for request in requests {
            state.on_room(request.wake());
        }
    }
    let mut idle = receivers.pop().unwrap();
    while idle.try_recv().is_ok() {}
    up(&mut state, 1);
    assert!(
        state.has_outbound_work(),
        "peer 1 is still being sent its table"
    );
    // Peer 1's end must outlive the test.
    std::mem::forget(receivers);
    (state, idle)
}

/// A peer being sent the whole table does not keep a change from one that is
/// idle: it goes in the hold that made it.
#[test]
fn another_peers_resend_does_not_hold_up_a_change() {
    for class in [None, Some(Class::Ordinary), Some(Class::Urgent)] {
        let (mut state, mut idle) = one_resending_and_one_idle();
        let route = Net::route_v4("203.0.113.9/32", 7);
        match class {
            None => state.originate_route(route),
            Some(class) => state.originate_routes_as(class, vec![route]),
        }
        let got = idle.try_recv();
        assert!(
            got.is_ok_and(|u| announces(&u, "203.0.113.9/32")),
            "{class:?}: not sent in the hold that made it"
        );
    }
}

/// The daemon's, with a time no test runs out of.
fn holds() -> Holds {
    let mut holds = Holds::daemon(Lifecycle::default());
    holds.limits.time = Duration::from_secs(3_600);
    holds
}

/// A batch to a peer that keeps up goes in full UPDATEs, but for the last of
/// each hold: 1,024 /32s of 5 octets fit in two of 4,096.
#[tokio::test]
async fn a_batch_to_a_peer_that_keeps_up_is_packed() {
    let (mut state, mut rx) = Net::new(1_024, &[]).into_parts();
    while rx.try_recv().is_ok() {}
    state.hold_limits.time = Duration::from_secs(3_600);
    let state = Arc::new(RwLock::new(state));
    let mut next = 0;
    apply_in_holds(&state, "grpc_originate_batch", &holds(), 1_024, |s, n| {
        let n = u32::try_from(n).unwrap();
        let run = (next..next + n).map(|i| Net::route_v4(&host(i), 1));
        s.originate_routes(run.collect());
        next += n;
    })
    .await
    .unwrap();
    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        updates.push(update.announced.len());
    }
    assert_eq!(updates.iter().sum::<usize>(), 1_024);
    assert!(updates.len() <= 2, "{} UPDATEs: {updates:?}", updates.len());
}
