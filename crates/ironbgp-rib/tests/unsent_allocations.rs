//! Memory allocated and given back by one operation of `UnsentIndex`
//! (ADR-101, ADR-071).
//!
//! Each runs while the daemon's state lock is held, so none may move or free
//! an amount of memory that grows with what is pending. Bound, from the
//! design: an operation allocates at most one chunk of 1,024 nodes of 48
//! bytes, and doubles the list of chunks, 24 bytes each. That is under 64 KiB
//! for the load below, and gives back only the old list, under 8 KiB.
//!
//! The load makes every structure large: each route gets a part (a withdrawn
//! route inside it), then all are removed, which frees every place, down to
//! the last.
//!
//! dhat counts the whole process, so this file holds a single test. Negative
//! control: the same count over a plain vector and a hash map of the same
//! number of entries, which move everything when they grow.

use std::net::Ipv4Addr;

use ironbgp_rib::UnsentIndex;
use ironbgp_types::Nlri;

#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

const ROUTES: u32 = 100_000;

/// The most bytes one call of `op` allocated, and the most it gave back.
#[derive(Debug, Default)]
struct Most {
    allocated: u64,
    freed: u64,
}

impl Most {
    fn of(&mut self, op: impl FnOnce()) {
        let before = dhat::HeapStats::get();
        op();
        let after = dhat::HeapStats::get();
        let allocated = after.total_bytes - before.total_bytes;
        let held = |s: &dhat::HeapStats| s.curr_bytes as u64;
        self.allocated = self.allocated.max(allocated);
        self.freed = self.freed.max(held(&before) + allocated - held(&after));
    }

    fn within_bounds(&self) -> bool {
        self.allocated < 64 * 1024 && self.freed < 8 * 1024
    }
}

#[test]
fn one_operation_moves_a_bounded_amount_of_memory() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let around = |i: u32| Nlri::new(Ipv4Addr::from(i << 8), 24).unwrap();
    let inside = |i: u32| Nlri::new(Ipv4Addr::from(i << 8 | 1), 32).unwrap();

    let mut index = UnsentIndex::new();
    let (mut insert, mut inherit, mut remove) = (Most::default(), Most::default(), Most::default());
    for i in 0..ROUTES {
        insert.of(|| index.insert(around(i), 9));
        inherit.of(|| index.inherit(inside(i), 5));
    }
    // The load is what it says: every route has a part.
    assert!((0..ROUTES).all(|i| index.get(around(i)).unwrap().part.is_some()));
    for i in 0..ROUTES {
        remove.of(|| assert!(index.remove(around(i)).is_some()));
    }
    assert!(index.is_empty());
    for (name, most) in [
        ("insert", &insert),
        ("inherit", &inherit),
        ("remove", &remove),
    ] {
        assert!(most.within_bounds(), "{name}: {most:?}");
    }

    let (mut vector, mut map) = (Vec::new(), std::collections::HashMap::new());
    let (mut push, mut put) = (Most::default(), Most::default());
    for i in 0..ROUTES {
        push.of(|| vector.push(i));
        put.of(|| assert!(map.insert(i, i).is_none()));
    }
    assert!(
        !push.within_bounds() && !put.within_bounds(),
        "{push:?} {put:?}"
    );
}
