//! [`live_records`] counts the attribute records alive, and comes back once
//! the routes that used them are gone (ADR-113, gate 3).
//!
//! The count is the process's, so this file holds one test.

use std::net::Ipv4Addr;

use ironbgp_rib::{
    AdjRibIn, AttrRecord, LocRib, PeerId, RecordTable, RouteBuilder, SharedRoute, live_records,
    oracle::AlwaysReachable,
};
use ironbgp_types::{AsPath, Med, Nlri, Origin};

fn prefix(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0xc612_0000 + i), 32).unwrap()
}

fn attrs(med: u32) -> ironbgp_rib::RouteAttrs {
    RouteBuilder::new(prefix(0), Origin::Igp, AsPath::new())
        .med(Med::new(med))
        .build()
        .attrs
}

#[test]
fn records_are_freed_with_their_last_route() {
    let (sender, local) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::UNSPECIFIED);
    let (sender, local) = (PeerId::from(sender), PeerId::from(local));
    let mut adj_in: AdjRibIn<Ipv4Addr> = AdjRibIn::new(sender);
    let mut loc_rib = LocRib::new();
    assert_eq!(live_records(), 0);

    // 1,000 routes in ten UPDATEs, each with attributes of its own.
    for update in 0..10 {
        let record = AttrRecord::new(attrs(update));
        for i in 0..100 {
            let route = SharedRoute::new(prefix(update * 100 + i), record.clone());
            adj_in.insert(route.clone());
            loc_rib.insert(sender, route, &AlwaysReachable);
        }
    }
    assert_eq!(live_records(), 10);

    // 1,000 originated, of three kinds, each prefix twice.
    let mut originated = RecordTable::new();
    for round in 0..2 {
        for i in 0..1_000 {
            let (record, _) = originated.intern(attrs(100 + (i + round) % 3), |a| a);
            let route = SharedRoute::new(prefix(i), record);
            let (_, replaced) = loc_rib.insert_replacing(local, route, &AlwaysReachable);
            assert_eq!(replaced.is_some(), round == 1);
            if let Some(replaced) = replaced {
                originated.release(&replaced);
            }
        }
    }
    assert_eq!((originated.len(), live_records()), (3, 13));

    // One route of an UPDATE replaced: its record stays for the others.
    let route = SharedRoute::new(prefix(0), AttrRecord::new(attrs(50)));
    adj_in.insert(route.clone());
    loc_rib.insert(sender, route, &AlwaysReachable);
    assert_eq!(live_records(), 14);
    // The other 99 withdrawn: it goes with the last.
    for i in 1..100 {
        assert_eq!(live_records(), 14);
        adj_in.withdraw(&prefix(i));
        loc_rib.withdraw(&sender, &prefix(i), &AlwaysReachable);
    }
    assert_eq!(live_records(), 13);

    // A reader's snapshot keeps the records it reads, until it is dropped.
    let snapshot = loc_rib.clone();
    drop(adj_in.clear());
    loc_rib.withdraw_peer(&sender, &AlwaysReachable);
    for i in 0..1_000 {
        let (_, removed) = loc_rib.withdraw_removing(&local, &prefix(i), &AlwaysReachable);
        originated.release(&removed.expect("originated"));
    }
    assert!(loc_rib.is_empty() && originated.is_empty());
    assert_eq!(live_records(), 13);
    drop(snapshot);
    assert_eq!(live_records(), 0);
}
