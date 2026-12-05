// daemon/retire_on_establish_tests.rs — a re-established session's old
// Adj-RIBs-Out are freed off the state lock, in both families.
//
// On Graceful Restart re-establishment (RFC 4724 §4.2) the peer's
// Adj-RIBs-Out are still full when `on_established` replaces them, under the
// state lock. Freeing a 3M-route IPv6 table takes about 250 ms, so the old
// table goes to the blocking pool (`retire_off_lock`), as IPv4's already did.
//
// The test gives the runtime one blocking thread and occupies it, so that a
// table handed to the pool cannot be freed until the test lets it. A table
// freed inline is gone before `on_established` returns. The table is
// observed through the strong count of an `Arc` only it (and its successor)
// can hold: the AS path of a route it carries.

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use pathvector_rib::RouteBuilder;
use pathvector_types::{AsPath, Asn, Origin};

use super::DaemonState;
use super::issue_81_82_tests::support::{a, drop_a, established_gr, p4, p6, reestablish_a};
use super::last_feasible_tests::drain;
use super::mutants::{Mutant, activate};

const V4: &str = "198.51.100.0/24";
const V6: &str = "2001:db8:77::/48";

/// The AS path A's Adj-RIB-Out of `family` holds for the originated route.
fn held_path(state: &DaemonState, v6: bool) -> Arc<AsPath> {
    let route_path = if v6 {
        state.adj_ribs_out_v6[&a()]
            .get(&p6(V6))
            .map(|r| Arc::clone(&r.as_path))
    } else {
        state.adj_ribs_out[&a()]
            .get(&p4(V4))
            .map(|r| Arc::clone(&r.as_path))
    };
    route_path.expect("A's Adj-RIB-Out holds the originated route")
}

/// Whether the old Adj-RIB-Out of the family (`v6`) was still alive when
/// `on_established` returned, and was freed once the blocking pool ran.
fn freed_off_lock(v6: bool, mutant: Option<Mutant>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let _context = runtime.enter();

    let (mut state, mut receivers, _fib) = established_gr();
    let path = AsPath::from_sequence(vec![Asn::new(64_999)]);
    state.originate_route(RouteBuilder::new(p4(V4), Origin::Igp, path.clone()).build());
    state.originate_route_v6(RouteBuilder::new(p6(V6), Origin::Igp, path).build());
    drain(&mut state, &mut receivers);
    drop_a(&mut state);
    let held = Arc::downgrade(&held_path(&state, v6));

    // Occupy the only blocking thread until `release` is sent.
    let (release, wait) = mpsc::channel::<()>();
    runtime.spawn_blocking(move || {
        let _ = wait.recv();
    });

    let switched_on = mutant.map(activate);
    reestablish_a(&mut state);
    drop(switched_on);
    let at_return = held.strong_count();

    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while held.strong_count() >= at_return && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let after_pool = held.strong_count();
    if after_pool < at_return {
        Ok(())
    } else {
        Err(format!(
            "the old table was not freed by the pool: {at_return} references when \
             on_established returned, {after_pool} after the pool ran"
        ))
    }
}

#[test]
fn reestablishment_frees_the_old_ipv6_adj_rib_out_off_the_lock() {
    freed_off_lock(true, None).unwrap();
}

#[test]
fn reestablishment_frees_the_old_ipv4_adj_rib_out_off_the_lock() {
    freed_off_lock(false, None).unwrap();
}

/// Negative control: with tables freed where they are replaced, the old one
/// is gone by the time `on_established` returns, and the check fails.
#[test]
fn negative_control_the_check_fails_when_tables_are_freed_inline() {
    for v6 in [true, false] {
        assert!(freed_off_lock(v6, Some(Mutant::RetiredInline)).is_err());
    }
}
