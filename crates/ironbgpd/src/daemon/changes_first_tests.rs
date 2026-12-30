//! A change goes to every peer that can take it before the pump does anything
//! older (#834).
//!
//! The expectation is ADR-082's, not the pump's: a single change goes ahead of
//! what is pending.

use super::mutants::{self, Mutant};
use super::origination::Class;
use super::urgent_tests::Net;

fn host(i: u32) -> String {
    format!("{}/32", std::net::Ipv4Addr::from(0xc612_0000 + i))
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
    net.state
        .withdraw_originated_route("203.0.113.9/32".parse().unwrap());
    let update = net.take().expect("one goes");
    assert_eq!(update.withdrawn, ["203.0.113.9/32"]);
}

/// Negative control: put ahead only after a pump, it is behind the backlog.
#[test]
#[should_panic(expected = "assertion `left == right` failed")]
fn the_room_check_fails_when_the_pump_goes_first() {
    let _on = mutants::activate(Mutant::SingleAheadAfterThePump);
    a_single_change_takes_the_room_it_finds();
}

/// Prefixes announced and withdrawn again while the peer takes nothing are
/// owed to nobody, and take no room.
#[test]
fn what_came_and_went_unsent_is_not_pending() {
    let mut net = Net::new(1, &[]);
    // The session's queue is full, of one route.
    net.originate(Class::Ordinary, &[("203.0.113.1/32", 1)]);
    net.originate(Class::Ordinary, &[("203.0.113.2/32", 2)]);
    let (before, _) = net.pending_v4();
    for class in [Class::Ordinary, Class::Urgent] {
        for i in 0..1_000 {
            net.originate(class, &[(&host(i), 1)]);
            // Each goes only after the next has come, so one is always newer.
            if let Some(last) = i.checked_sub(1) {
                net.withdraw(class, &host(last));
            }
            let (pending, times) = net.pending_v4();
            assert!(pending <= before + 2, "{class:?} {i}: {pending} pending");
            assert!(times <= pending + 1, "{class:?} {i}: {times} times");
        }
        net.withdraw(class, &host(999));
        assert_eq!(net.pending_v4().0, before, "{class:?}");
    }
}
