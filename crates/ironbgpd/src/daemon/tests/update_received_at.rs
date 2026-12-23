//! The routes of one received UPDATE carry one `received_at`.
//!
//! RFC 4271 does not define `received_at`. It is the time a route was
//! received, used for best-path tie-breaking. ADR-084 keeps it in an
//! Adj-RIB-Out's shared attribute sets, so that `get` returns the route as
//! it was stored. Its premise is that "routes from one UPDATE share their
//! attributes and arrive in the same second".
//!
//! An UPDATE is received at one time, so all of its routes are received
//! together. They must carry that one time, read once, not each the time it
//! was built. Built one by one, an UPDATE decoded across a second boundary
//! carried two times, and its routes, alike in every attribute, kept two
//! sets in every Adj-RIB-Out. That is the same defect as the
//! `OriginateRoutes` batch's. A clock that crosses the boundary halfway
//! through the UPDATE makes the check independent of when it runs.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::daemon::mutants::{Mutant, activate};
use crate::daemon::route::received_clock;

const LOCAL_AS: u32 = 64496;
const SOURCE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const RECEIVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
/// Prefixes in the UPDATE: /32s in 198.51.100.0/24.
const N: u32 = 200;

fn peers() -> [(IpAddr, u32); 2] {
    [(IpAddr::V4(SOURCE), 64497), (IpAddr::V4(RECEIVER), 64498)]
}

/// A clock reading `1_000` for its first `before` readings, `1_001` after.
fn crossing(before: u32) -> received_clock::Clock {
    let readings = AtomicU32::new(0);
    Arc::new(move || {
        if readings.fetch_add(1, Ordering::Relaxed) < before {
            1_000
        } else {
            1_001
        }
    })
}

/// One UPDATE from the source announcing `N` /32s with one attribute set;
/// returns the distinct `received_at` of the Loc-RIB's routes and the
/// receiver's Adj-RIB-Out attribute sets.
fn receive_one_update() -> (Vec<u32>, usize, usize) {
    let (mut state, _rxs) = make_state(LOCAL_AS, &peers());
    for (ip, asn) in peers() {
        let IpAddr::V4(id) = ip else { unreachable!() };
        state.on_established(
            ip,
            id,
            PeerType::External,
            asn,
            90,
            &[Capability::FourByteAsn(asn)],
            None,
        );
    }
    let update = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(64497)])),
            PathAttribute::NextHop(SOURCE),
        ],
        announced: (0..N)
            .map(|i| {
                let host = u8::try_from(i).unwrap();
                Nlri::new(Ipv4Addr::new(198, 51, 100, host), 32).unwrap()
            })
            .collect(),
    };
    assert!(state.on_route_update(IpAddr::V4(SOURCE), update).is_none());
    let stamps: BTreeSet<u32> = state
        .rib
        .loc_rib
        .best_routes()
        .map(|(_, r)| r.received_at())
        .collect();
    let out = &state.adj_ribs_out[&IpAddr::V4(RECEIVER)];
    (
        stamps.into_iter().collect(),
        out.len(),
        out.attribute_sets(),
    )
}

/// Regression: an UPDATE received across a second boundary gives all its
/// routes the UPDATE's time, the clock's first reading, and they share one
/// attribute set in the receiver's Adj-RIB-Out.
#[test]
fn an_update_received_across_a_second_gives_its_routes_one_time() {
    let _clock = received_clock::set(crossing(N / 2));
    let (stamps, routes, sets) = receive_one_update();
    assert_eq!(stamps, [1_000], "the UPDATE's time");
    assert_eq!(routes, N as usize, "precondition: every route sent");
    assert_eq!(sets, 1);
}

/// Negative control: stamped route by route, as before, the same UPDATE
/// across the same boundary carries two times and keeps two sets.
#[test]
fn the_check_fails_when_an_updates_routes_are_stamped_one_by_one() {
    let _clock = received_clock::set(crossing(N / 2));
    let _mutant = activate(Mutant::UpdateStampedPerRoute);
    let (stamps, routes, sets) = receive_one_update();
    assert_eq!(stamps, [1_000, 1_001]);
    assert_eq!(routes, N as usize);
    assert_eq!(sets, 2);
}
