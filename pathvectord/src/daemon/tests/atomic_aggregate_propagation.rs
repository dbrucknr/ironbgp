//! RFC 4271 §5.1.6, a received ATOMIC_AGGREGATE (issue #231):
//!
//! > A BGP speaker that receives a route with the ATOMIC_AGGREGATE
//! > attribute SHOULD NOT remove the attribute when propagating the route
//! > to other speakers.
//! >
//! > A BGP speaker that receives a route with the ATOMIC_AGGREGATE
//! > attribute MUST NOT make any NLRI of that route more specific (as
//! > defined in 9.1.4) when advertising this route to other BGP speakers.
//!
//! So every peer the route is sent to, internal or external, gets the
//! attribute and exactly the prefix that was received: nothing longer.

use super::*;

#[test]
fn a_received_atomic_aggregate_is_propagated_with_its_prefix_unchanged() {
    let from: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let external: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let internal: Ipv4Addr = "10.0.0.4".parse().unwrap();
    let (mut state, mut rxs) = make_state(
        65001,
        &[
            (IpAddr::V4(from), 65009),
            (IpAddr::V4(external), 65003),
            (IpAddr::V4(internal), 65001),
        ],
    );
    for (ip, asn, kind) in [
        (from, 65009, PeerType::External),
        (external, 65003, PeerType::External),
        (internal, 65001, PeerType::Internal),
    ] {
        state.on_established(IpAddr::V4(ip), ip, kind, asn, 90, &[], None);
    }
    drain_all(&mut rxs);

    let aggregate = nlri("10.0.0.0/8");
    state.on_route_update(
        IpAddr::V4(from),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65009)])),
                PathAttribute::NextHop(from),
                PathAttribute::AtomicAggregate,
                PathAttribute::Aggregator(Aggregator::new(Asn::new(65009), from)),
            ],
            announced: vec![aggregate],
        },
    );
    state.flush_pending();

    for to in [external, internal] {
        let rx = rxs.get_mut(&IpAddr::V4(to)).unwrap();
        let mut sent = Vec::new();
        while let Ok(m) = rx.try_recv() {
            sent.push(m);
        }
        let announced: Vec<_> = sent.iter().flat_map(|m| m.announced.iter()).collect();
        assert_eq!(
            announced,
            vec![&aggregate],
            "{to} must be sent the received prefix and nothing more specific"
        );
        let update = sent
            .iter()
            .find(|m| m.announced.contains(&aggregate))
            .unwrap();
        assert!(
            update
                .attributes
                .iter()
                .any(|a| matches!(a, PathAttribute::AtomicAggregate)),
            "{to} must be sent ATOMIC_AGGREGATE: {:?}",
            update.attributes
        );
    }
}
