//! Heap bytes the rare attributes of received routes cost per route.
//!
//! Every route of one UPDATE shares one `RareAttrs` allocation. Without an
//! interner, UPDATEs with equal communities each made their own: on a full
//! table from 8 peers, 958,378 sets of 168 bytes each (plus their `Vec`s)
//! held 224,350 distinct values (the 2026-12-22 memory study). The
//! daemon now passes each UPDATE's set through a [`RareAttrsInterner`]
//! shared by all peers (ADR-103), so equal values are one allocation.
//!
//! The workload: 20,000 UPDATEs of one route each, as a table dump of
//! distinct paths sends them, cycling through 64 distinct sets of three
//! standard communities and one large community. Counted by dhat as requested
//! bytes, so deterministic. What is counted is what the routes' `rare`
//! pointers hold and the interner's table, not the vector of pointers, which
//! is the same either way.
//!
//! Negative control: one set per UPDATE, as before, measured the same way,
//! exceeds the budget many times over.

use std::sync::Arc;

use ironbgp_rib::{RareAttrs, RareAttrsInterner};
use ironbgp_types::{Community, LargeCommunity};

#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

fn live() -> usize {
    dhat::HeapStats::get().curr_bytes
}

const UPDATES: u32 = 20_000;
const DISTINCT: u32 = 64;

/// The set the `i`th UPDATE carries, freshly allocated as decoding makes it.
fn received(i: u32) -> Option<Arc<RareAttrs>> {
    let v = u16::try_from(i % DISTINCT).unwrap();
    RareAttrs {
        communities: vec![
            Community::from_parts(64512, 1),
            Community::from_parts(64512, 100 + v),
            Community::from_parts(64513, v),
        ],
        large_communities: vec![LargeCommunity::new(64512, 1, u32::from(v))].into(),
        ..RareAttrs::default()
    }
    .into_shared()
}

/// Bytes per route held after storing every UPDATE's set, beyond the vector
/// of pointers.
fn bytes_per_route(store: impl Fn(Option<Arc<RareAttrs>>) -> Option<Arc<RareAttrs>>) -> f64 {
    let mut routes = Vec::with_capacity(UPDATES as usize);
    let before = live();
    for i in 0..UPDATES {
        routes.push(store(received(i)));
    }
    let bytes = live() - before;
    drop(routes);
    // Counts here stay far below 2^52.
    #[allow(clippy::cast_precision_loss)]
    let per = bytes as f64 / f64::from(UPDATES);
    per
}

/// Budget: the 64 sets (about 230 bytes each with their vectors) and the
/// interner's table, spread over 20,000 routes, are about 1 byte a route;
/// 8 leaves room for the table's growth, not for a set per UPDATE.
const BUDGET: f64 = 8.0;

/// One test: dhat's counts are per process.
#[test]
fn received_rare_attributes_stay_within_budget() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let interner = std::cell::RefCell::new(RareAttrsInterner::new());
    let before = live();
    let interned = bytes_per_route(|rare| interner.borrow_mut().intern(rare));
    let held_by_interner = live() - before;
    println!(
        "interned: {interned:.1} bytes a route ({held_by_interner} bytes still held by the \
         interner's table and its unused sets)"
    );
    assert!(
        interned <= BUDGET,
        "interned: {interned:.1} bytes a route > {BUDGET}"
    );
    // Released: the interner frees every set at its next sweep.
    interner.borrow_mut().sweep();
    assert!(interner.borrow().is_empty());

    // Negative control: one set per UPDATE.
    let per_update = bytes_per_route(|rare| rare);
    println!("one set per UPDATE: {per_update:.1} bytes a route");
    assert!(
        per_update > 20.0 * BUDGET,
        "one set per UPDATE measured {per_update:.1} bytes a route; the count is not seeing them"
    );
}
