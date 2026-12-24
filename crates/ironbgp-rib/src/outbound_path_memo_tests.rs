//! The eBGP `AS_PATH` memo of `prepare_outbound` (#509).
//!
//! RFC 4271 §5.1.2: a speaker advertising a route to an external peer
//! "SHALL prepend its own AS number as the last element of the sequence"
//! (or a new `AS_SEQUENCE` segment when the first is a set or full). RFC 5065
//! §5.3: confederation segments are removed before the route leaves the
//! confederation. Neither depends on anything but the path and the AS, so a
//! run of routes with one path needs that path made once.
//!
//! Counted bound: one path made per run of consecutive routes with an equal
//! path and the same AS, whether the routes share the path's allocation or
//! each has a copy. Control: `Mutant::EbgpPathEveryRoute`, which makes one
//! per route. Equivalence: a property test checks every prepared route
//! against an oracle written here from the two clauses above, and against
//! the old algorithm.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_types::{AsPath, AsPathSegment, Asn, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;

use super::{paths_made, prepare_outbound, prepare_outbound_v6};
use crate::mutants::{Mutant, activate};
use crate::{Route, RouteBuilder};

const LOCAL_AS: u32 = 64496;
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn nlri(i: usize) -> Nlri<Ipv4Addr> {
    let host = u8::try_from(i % 256).unwrap();
    let net = [[192, 0, 2], [198, 51, 100], [203, 0, 113]][i / 256];
    Nlri::new(Ipv4Addr::new(net[0], net[1], net[2], host), 32).unwrap()
}

/// A path with a confederation segment ahead of its sequence, so the strip
/// has something to remove.
fn path(origin_as: u32) -> AsPath {
    AsPath::from_segments(vec![
        AsPathSegment::ConfedSequence(vec![Asn::new(64510)]),
        AsPathSegment::Sequence(vec![Asn::new(64500), Asn::new(origin_as)]),
    ])
}

fn route(i: usize, path: &Arc<AsPath>) -> Route<Ipv4Addr> {
    let mut route = RouteBuilder::new(nlri(i), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(Ipv4Addr::new(198, 51, 100, 1)))
        .build();
    route.as_path = Arc::clone(path);
    route
}

/// `(paths made, distinct path allocations among the routes out)` for `RUNS` runs of `RUN`
/// routes, run `r` with path `r % 2`; `copies` gives each route its own copy
/// of the path instead of a shared one.
const RUN: usize = 100;
const RUNS: usize = 6;

fn count(copies: bool) -> (usize, usize) {
    let shared = [Arc::new(path(64501)), Arc::new(path(64502))];
    paths_made::take();
    // Kept, so that a freed path's address is not counted again.
    let mut out = Vec::new();
    for i in 0..RUN * RUNS {
        let p = &shared[(i / RUN) % 2];
        let p = if copies {
            Arc::new((**p).clone())
        } else {
            Arc::clone(p)
        };
        out.push(prepare_outbound(
            route(i, &p),
            PeerType::External,
            LOCAL_AS,
            LOCAL_AS,
            NEXT_HOP,
            false,
        ));
    }
    let distinct: HashSet<usize> = out
        .iter()
        .map(|r| Arc::as_ptr(&r.as_path) as usize)
        .collect();
    (paths_made::take(), distinct.len())
}

#[test]
fn a_run_of_routes_with_one_path_makes_its_ebgp_path_once() {
    for copies in [false, true] {
        assert_eq!(count(copies), (RUNS, RUNS), "copies: {copies}");
    }
}

#[test]
fn the_path_count_fails_when_every_route_makes_its_path() {
    let _m = activate(Mutant::EbgpPathEveryRoute);
    assert_eq!(count(false), (RUN * RUNS, RUN * RUNS));
}

/// The same path, but toward peers with different public ASes (a
/// confederation's identifier and our own AS): each AS gets its own path.
#[test]
fn another_public_as_makes_another_path() {
    let p = Arc::new(path(64501));
    let to = |public_as| {
        prepare_outbound(
            route(0, &p),
            PeerType::External,
            LOCAL_AS,
            public_as,
            NEXT_HOP,
            false,
        )
        .attrs
        .as_path
    };
    let (a, b, a_again) = (to(64496), to(64511), to(64496));
    assert_eq!(
        a.segments()[0],
        AsPathSegment::Sequence(vec![Asn::new(64496), Asn::new(64500), Asn::new(64501)])
    );
    assert_eq!(
        b.segments()[0],
        AsPathSegment::Sequence(vec![Asn::new(64511), Asn::new(64500), Asn::new(64501)])
    );
    assert_eq!(*a_again, *a);
}

/// The oracle: RFC 5065 §5.3, then RFC 4271 §5.1.2, written from the text.
fn expected(path: &AsPath, public_as: u32) -> AsPath {
    let mut segments: Vec<AsPathSegment> = path
        .segments()
        .iter()
        .filter(|s| {
            !matches!(
                s,
                AsPathSegment::ConfedSequence(_) | AsPathSegment::ConfedSet(_)
            )
        })
        .cloned()
        .collect();
    let asn = Asn::new(public_as);
    match segments.first_mut() {
        Some(AsPathSegment::Sequence(asns)) if asns.len() < 255 => asns.insert(0, asn),
        _ => segments.insert(0, AsPathSegment::Sequence(vec![asn])),
    }
    AsPath::from_segments(segments)
}

fn arb_segment() -> impl Strategy<Value = AsPathSegment> {
    let asns = || prop::collection::vec((64496u32..64512).prop_map(Asn::new), 1..4);
    prop_oneof![
        4 => asns().prop_map(AsPathSegment::Sequence),
        1 => asns().prop_map(AsPathSegment::Set),
        1 => asns().prop_map(AsPathSegment::ConfedSequence),
        1 => asns().prop_map(AsPathSegment::ConfedSet),
        // A full sequence: the prepend opens a new segment.
        1 => Just(AsPathSegment::Sequence(vec![Asn::new(64500); 255])),
    ]
}

proptest! {
    /// Every prepared route, IPv4 and IPv6, over a sequence of routes drawn
    /// from a few paths (shared, copied or new) and two public ASes, is what
    /// the oracle and the old algorithm give, field for field.
    #[test]
    fn prepared_routes_are_as_without_the_memo(
        paths in prop::collection::vec(prop::collection::vec(arb_segment(), 0..4), 1..4),
        picks in prop::collection::vec((0usize..4, any::<bool>(), any::<bool>(), 0u8..3), 1..60),
    ) {
        let shared: Vec<Arc<AsPath>> =
            paths.iter().map(|s| Arc::new(AsPath::from_segments(s.clone()))).collect();
        for (i, &(which, copy, other_as, kind)) in picks.iter().enumerate() {
            let p = &shared[which % shared.len()];
            let p = if copy { Arc::new((**p).clone()) } else { Arc::clone(p) };
            let public_as = if other_as { 64511 } else { LOCAL_AS };
            let peer_type = [PeerType::External, PeerType::ConfedMember, PeerType::Internal][usize::from(kind)];
            let r4 = route(i % 700, &p);
            let mut r6: Route<Ipv6Addr> = RouteBuilder::new(
                Nlri::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, u16::try_from(i).unwrap()), 128).unwrap(),
                Origin::Igp,
                AsPath::new(),
            )
            .build();
            r6.as_path = Arc::clone(&p);
            let local6 = Some(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
            let fast4 = prepare_outbound(r4.clone(), peer_type, LOCAL_AS, public_as, NEXT_HOP, false);
            let fast6 = prepare_outbound_v6(r6.clone(), peer_type, LOCAL_AS, public_as, local6, false);
            let (old4, old6) = {
                let _m = activate(Mutant::EbgpPathEveryRoute);
                (
                    prepare_outbound(r4, peer_type, LOCAL_AS, public_as, NEXT_HOP, false),
                    prepare_outbound_v6(r6, peer_type, LOCAL_AS, public_as, local6, false),
                )
            };
            prop_assert_eq!(&fast4, &old4);
            prop_assert_eq!(&fast6, &old6);
            if peer_type == PeerType::External {
                prop_assert_eq!(&*fast4.as_path, &expected(&p, public_as));
                prop_assert_eq!(&*fast6.as_path, &expected(&p, public_as));
            }
        }
    }
}
