// daemon/lock_hold_survey_tests.rs — how long the operations that can walk a
// whole table run, at table scale (#107, #281 part 4).
//
// Each function timed here runs, in the daemon, inside one hold of the state
// write lock (`event_batch`, `gr_deadline`, `rpki_reeval`, `grpc_originate`),
// so its wall-clock time is that hold. Not assertions: timings depend on the
// machine, so every test is `#[ignore]`d. Run them with
//
// ```text
// IRONBGP_SURVEY_N=3000000 cargo test --release -p ironbgpd lock_hold_survey \
//     -- --ignored --nocapture --test-threads 1
// ```
//
// Two table shapes:
//
// * **originated** — the deployment profile: N /32s originated through the
//   API, two eBGP peers (A with Graceful Restart, B without) that announce
//   nothing and have each been sent the whole table;
// * **received** — outside the profile: peer A announces the N prefixes
//   itself, so every per-peer pass (stale marking, End-of-RIB sweep, RPKI
//   re-evaluation) has N routes to visit.

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{Capability, GracefulRestartFamily, PathAttribute, UpdateMessage};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Nlri, Origin, PeerType};

use super::DaemonState;
use super::last_feasible_tests::{AS_A, AS_B, LOCAL_AS, PEER_A, PEER_B, RESOLVABLE_V4, Receivers};
use super::tests::make_state;

fn n() -> u32 {
    std::env::var("IRONBGP_SURVEY_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3_000_000)
}

fn a() -> IpAddr {
    IpAddr::V4(PEER_A)
}

fn b() -> IpAddr {
    IpAddr::V4(PEER_B)
}

/// The `i`th of the N prefixes: /32s from 10.0.0.0 up.
fn prefix(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
}

fn gr_caps() -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: vec![GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved: true,
            }],
        },
    ]
}

/// A (Graceful Restart) and B, both eBGP and Established.
fn two_peers() -> (DaemonState, Receivers) {
    let (mut state, rx) = make_state(LOCAL_AS, &[(a(), AS_A), (b(), AS_B)]);
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, &gr_caps(), None);
    let plain = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
    state.on_established(b(), PEER_B, PeerType::External, AS_B, 90, &plain, None);
    (state, rx)
}

/// Sends everything owed to every peer, discarding the UPDATEs.
fn settle(state: &mut DaemonState, rx: &mut Receivers) {
    loop {
        state.flush_pending();
        state.pump_all();
        let mut got = false;
        for r in rx.values_mut() {
            while r.try_recv().is_ok() {
                got = true;
            }
        }
        if !got
            && !state
                .outbound
                .values()
                .any(super::outbound_queue::PeerQueue::has_work)
        {
            break;
        }
    }
}

fn originate_n(state: &mut DaemonState, rx: &mut Receivers, n: u32) {
    let mut i = 0;
    while i < n {
        let end = (i + 10_000).min(n);
        let routes = (i..end)
            .map(|k| {
                RouteBuilder::new(prefix(k), Origin::Igp, AsPath::from_sequence(vec![]))
                    .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
                    .peer_type(PeerType::Local)
                    .build()
            })
            .collect();
        state.originate_routes(routes);
        settle(state, rx);
        i = end;
    }
}

fn announce_n_from_a(state: &mut DaemonState, rx: &mut Receivers, n: u32) {
    let mut i = 0;
    while i < n {
        let end = (i + 1_000).min(n);
        let msg = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_A)])),
                PathAttribute::NextHop(RESOLVABLE_V4),
            ],
            announced: (i..end).map(prefix).collect(),
        };
        state.on_route_update(a(), msg);
        if (end / 1_000) % 100 == 0 {
            settle(state, rx);
        }
        i = end;
    }
    settle(state, rx);
}

fn report(what: &str, n: u32, took: Duration) {
    println!("SURVEY n={n} {what}: {:.1} ms", took.as_secs_f64() * 1e3);
}

fn timed(what: &str, n: u32, f: impl FnOnce()) {
    let started = Instant::now();
    f();
    report(what, n, started.elapsed());
}

/// The deployment profile: N originated, A and B sent the whole table.
#[test]
#[ignore = "performance measurement; see the file comment"]
fn lock_hold_survey_originated() {
    let n = n();
    let (mut state, mut rx) = two_peers();
    originate_n(&mut state, &mut rx, n);
    assert_eq!(state.adj_ribs_out[&a()].len(), n as usize);

    // A snapshot alive (a `ListRoutes` or `WatchRoutes` walking it) while a
    // block is made: the block's hold copies the whole RIB.
    let snapshot = state.snapshot();
    let extra = RouteBuilder::new(prefix(n), Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Local)
        .build();
    timed("block while a snapshot is held (grpc_originate)", n, || {
        state.originate_route(extra);
    });
    drop(snapshot);
    timed("unblock, no snapshot held (grpc_withdraw)", n, || {
        state.withdraw_originated_route(prefix(n));
    });
    settle(&mut state, &mut rx);

    timed(
        "RPKI re-evaluation, nothing received (rpki_reeval)",
        n,
        || {
            state.reevaluate_all_import_policies();
        },
    );

    // Any route change in the kernel table next hops resolve against.
    timed("kernel routing-table change (fib_change)", n, || {
        state.on_fib_change();
    });
    settle(&mut state, &mut rx);

    timed(
        "GR stale marking of A (event_batch, on_terminated)",
        n,
        || {
            state.on_terminated(a(), TerminationReason::Unclean, false);
        },
    );
    settle(&mut state, &mut rx);

    let events = state.route_watchers.subscribe_synced(&state.rib);
    timed("GR Restart Time expiry of A (gr_deadline)", n, || {
        state.on_gr_deadline_expired(a());
    });
    let emitted = events.pending();
    println!("SURVEY n={n} route events from the expiry: {emitted}");
    let started = Instant::now();
    settle(&mut state, &mut rx);
    report(
        "sending what the expiry queued (outside the hold)",
        n,
        started.elapsed(),
    );
}

/// The expiry's parts, apart: what freeing A's Adj-RIB-Out alone costs.
#[test]
#[ignore = "performance measurement; see the file comment"]
fn lock_hold_survey_adj_rib_out_free() {
    let n = n();
    let (mut state, mut rx) = two_peers();
    originate_n(&mut state, &mut rx, n);
    let table = state.adj_ribs_out.remove(&a()).unwrap();
    timed("freeing one peer's Adj-RIB-Out", n, || drop(table));
    let started = Instant::now();
    let walked: Vec<Nlri<Ipv4Addr>> = state.rib.loc_rib.best_routes().map(|(p, _)| p).collect();
    report("collecting every Loc-RIB prefix", n, started.elapsed());
    assert_eq!(walked.len(), n as usize);
    let started = Instant::now();
    let copy = (*state.rib).clone();
    report(
        "copying the RibSnapshot (Arc::make_mut)",
        n,
        started.elapsed(),
    );
    drop(copy);
}

/// Outside the profile: A itself announced the N prefixes.
#[test]
#[ignore = "performance measurement; see the file comment"]
fn lock_hold_survey_received() {
    let n = n();
    let (mut state, mut rx) = two_peers();
    announce_n_from_a(&mut state, &mut rx, n);
    assert_eq!(state.adj_ribs_in[&a()].len(), n as usize);

    timed("RPKI re-evaluation, A's N routes (rpki_reeval)", n, || {
        state.reevaluate_all_import_policies();
    });
    settle(&mut state, &mut rx);

    timed("GR stale marking of A's N routes (event_batch)", n, || {
        state.on_terminated(a(), TerminationReason::Unclean, false);
    });
    settle(&mut state, &mut rx);

    // A comes back and sends End-of-RIB without refreshing anything.
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, &gr_caps(), None);
    settle(&mut state, &mut rx);
    let eor = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    };
    timed(
        "End-of-RIB stale sweep of N routes (event_batch)",
        n,
        || {
            state.on_route_update(a(), eor);
        },
    );
    settle(&mut state, &mut rx);

    // Again with the routes present: lose A, then let its Restart Time pass.
    announce_n_from_a(&mut state, &mut rx, n);
    state.on_terminated(a(), TerminationReason::Unclean, false);
    settle(&mut state, &mut rx);
    timed(
        "GR Restart Time expiry with N stale (gr_deadline)",
        n,
        || {
            state.on_gr_deadline_expired(a());
        },
    );
}

/// Outside the profile: A announced N IPv4 and N IPv6 routes, and the host's
/// addresses change (#318), touching none of the routes and then all of them.
/// The longest hold, its parts, and how many there were.
#[test]
#[ignore = "performance measurement; see the file comment"]
fn lock_hold_survey_own_addresses() {
    use std::sync::{Arc, Mutex};

    use ironbgp_session::message::{MpReachNlri, Prefix};
    use ironbgp_sys::fib::{Ipv4Prefix, Ipv6Prefix, OwnAddresses};

    let n = n();
    let (mut state, mut rx) = make_state(LOCAL_AS, &[(a(), AS_A), (b(), AS_B)]);
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, &caps, None);
    state.on_established(b(), PEER_B, PeerType::External, AS_B, 90, &caps, None);
    announce_n_from_a(&mut state, &mut rx, n);
    let v6_next_hop: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
    for from in (0..n).step_by(1_000) {
        let prefixes = (from..(from + 1_000).min(n))
            .map(|i| {
                let addr = (0x2001_0db8_u128 << 96) | (1 << 80) | u128::from(i);
                Prefix::V6(Nlri::new(addr.into(), 128).unwrap())
            })
            .collect();
        let msg = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_A)])),
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(v6_next_hop),
                    prefixes,
                }),
            ],
            announced: vec![],
        };
        state.on_route_update(a(), msg);
        if from % 100_000 == 0 {
            settle(&mut state, &mut rx);
        }
    }
    settle(&mut state, &mut rx);
    assert_eq!(state.adj_ribs_in_v6[&a()].len(), n as usize);

    let own = Arc::new(Mutex::new(OwnAddresses::default()));
    let read = Arc::clone(&own);
    state.read_own_addresses_with(move || read.lock().unwrap().clone());
    let addresses = |v4: &str, v6: std::net::Ipv6Addr| {
        OwnAddresses::new(
            [Ipv4Prefix::new(v4.parse().unwrap(), 32).unwrap()],
            [Ipv6Prefix::new(v6, 128).unwrap()],
        )
    };
    let none = addresses("203.0.113.1", "2001:db8::99".parse().unwrap());
    let every = addresses(&RESOLVABLE_V4.to_string(), v6_next_hop);
    for (what, to) in [
        ("touching no route", none),
        ("touching every route", every),
        ("undone", OwnAddresses::default()),
    ] {
        *own.lock().unwrap() = to;
        let mut holds = Vec::new();
        let started = Instant::now();
        state.on_fib_change();
        let step = started.elapsed();
        state.flush_pending();
        holds.push((started.elapsed(), step));
        while state.fib_recompute_owed() {
            let started = Instant::now();
            state.step_fib_recompute();
            let step = started.elapsed();
            state.flush_pending();
            holds.push((started.elapsed(), step));
        }
        holds.sort_unstable();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let total: Duration = holds.iter().map(|h| h.0).sum();
        let (longest, step) = holds[holds.len() - 1];
        println!(
            "SURVEY n={n}+{n} addresses changed, {what}: {} holds, {:.0} ms in all, median \
             {:.2} ms, p99 {:.2} ms, longest {:.2} ms (step {:.2} ms), next {:.2?}",
            holds.len(),
            ms(total),
            ms(holds[holds.len() / 2].0),
            ms(holds[holds.len() * 99 / 100].0),
            ms(longest),
            ms(step),
            holds
                .iter()
                .rev()
                .skip(1)
                .take(5)
                .map(|h| ms(h.0))
                .collect::<Vec<_>>(),
        );
        settle(&mut state, &mut rx);
    }
}
