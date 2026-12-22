#![no_main]
#![forbid(unsafe_code)]

// The Loc-RIB's compact peer index and inline candidate (ADR-104) against a
// reference model of the structure it replaced: candidates keyed by peer
// address, selection over `(PeerId, route)` pairs, no index to reuse. The
// bytes are a sequence of announcements, withdrawals, session losses (a
// peer's removal), Graceful Restart stale marking and sweeps (RFC 4724
// §4.2), and next hops that stop or start resolving with every prefix re-run.
//
// After every operation, from the operations alone: the same best route and
// peer per prefix, the same candidates, counts and wins per peer, the same
// prefix order, and the Loc-RIB's audit of its peer slots against a recount.
// The driver is `ironbgp_rib::model::run`, shared with the crate's property
// test, so the two exercise the same comparison.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    ironbgp_rib::model::run(data);
});
