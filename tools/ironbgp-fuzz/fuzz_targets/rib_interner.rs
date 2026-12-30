#![no_main]
#![forbid(unsafe_code)]

// The received-attribute interner (crates/ironbgp-rib/src/intern.rs, ADR-025,
// ADR-104) against the code it replaced: every route keeping the set it was
// given. The bytes are a sequence of operations on a table of route slots, as
// the daemon's Adj-RIB-In, Loc-RIB and policy apply them:
//
// - store a route with one of a few attribute values in a slot (an UPDATE,
//   replacing what the slot held), interned in one world and not in the other;
// - rewrite one slot's communities in place (`Arc::make_mut`, as import or
//   export policy does), never seen by another slot;
// - withdraw a slot; sweep when due; a heartbeat tick, which settles once work
//   stops.
//
// After every operation, from the operations alone:
//
// - each slot holds the same value in both worlds: interning never lets one
//   route's change reach another, and never merges unequal values;
// - in the interned world, equal stored values are one allocation, and the
//   interner holds that allocation;
// - the interner never holds two entries for one value: at most the 8 values
//   there are;
// - and at the end, once every slot is withdrawn and a quiet tick passes, it
//   is empty.

use std::sync::Arc;

use ironbgp_rib::{RareAttrs, RareAttrsInterner};
use ironbgp_types::{Community, LargeCommunity};
use libfuzzer_sys::fuzz_target;

const SLOTS: usize = 16;

/// One of 8 values: two community lists that differ only in order, a large
/// community, and their combinations.
fn value(v: u8) -> RareAttrs {
    let v = v % 8;
    let mut rare = RareAttrs::default();
    rare.communities = match v % 4 {
        0 => vec![],
        1 => vec![Community::from_parts(64512, 1)],
        2 => vec![Community::from_parts(64512, 1), Community::from_parts(64512, 2)],
        _ => vec![Community::from_parts(64512, 2), Community::from_parts(64512, 1)],
    };
    if v >= 4 {
        rare.large_communities = vec![LargeCommunity::new(64512, 1, 2)].into();
    }
    rare
}

struct Worlds {
    interner: RareAttrsInterner,
    interned: Vec<Option<Arc<RareAttrs>>>,
    plain: Vec<Option<Arc<RareAttrs>>>,
}

impl Worlds {
    fn check(&self) {
        for (i, (a, b)) in self.interned.iter().zip(&self.plain).enumerate() {
            assert_eq!(a.as_deref(), b.as_deref(), "slot {i}");
        }
    }

    /// Equal values stored through `intern` are one allocation the interner
    /// holds. A slot rewritten in place holds its own copy, outside it.
    fn check_shared(&self, rewritten: &[bool; SLOTS]) {
        for (i, a) in self.interned.iter().enumerate() {
            let Some(a) = a else { continue };
            if rewritten[i] {
                continue;
            }
            assert!(self.interner.holds(a), "slot {i}: not the interned allocation");
            for (j, b) in self.interned.iter().enumerate().skip(i + 1) {
                if let Some(b) = b
                    && !rewritten[j]
                    && **a == **b
                {
                    assert!(Arc::ptr_eq(a, b), "slots {i} and {j}: equal, not shared");
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut w = Worlds {
        interner: RareAttrsInterner::new(),
        interned: vec![None; SLOTS],
        plain: vec![None; SLOTS],
    };
    let mut rewritten = [false; SLOTS];
    for pair in data.chunks(2) {
        let (op, arg) = (pair[0], pair.get(1).copied().unwrap_or(0));
        let slot = usize::from(arg) % SLOTS;
        match op % 6 {
            0 | 1 => {
                let v = value(arg / 16);
                w.interned[slot] = w.interner.intern(v.clone().into_shared());
                w.plain[slot] = v.into_shared();
                rewritten[slot] = false;
            }
            2 => {
                for slots in [&mut w.interned, &mut w.plain] {
                    if let Some(rare) = &mut slots[slot] {
                        Arc::make_mut(rare)
                            .communities
                            .push(Community::from_parts(64512, 99));
                    }
                }
                if w.interned[slot].is_some() {
                    rewritten[slot] = true;
                }
            }
            3 => {
                w.interned[slot] = None;
                w.plain[slot] = None;
                w.interner.released(1);
            }
            4 => {
                w.interner.maybe_sweep();
            }
            _ => {
                if w.interner.settle_due() {
                    w.interner.settle();
                }
            }
        }
        assert!(w.interner.len() <= 8, "{} entries", w.interner.len());
        w.check();
        w.check_shared(&rewritten);
    }
    // Every route withdrawn, then a quiet tick and a settle pass: nothing is
    // left.
    let held = w.interned.iter().flatten().count();
    w.interned.clear();
    w.plain.clear();
    w.interner.released(held);
    for _ in 0..=ironbgp_rib::SETTLE_TICKS {
        if w.interner.settle_due() {
            w.interner.settle();
        }
    }
    assert!(
        w.interner.is_empty(),
        "{} entries left with no route",
        w.interner.len()
    );
});
