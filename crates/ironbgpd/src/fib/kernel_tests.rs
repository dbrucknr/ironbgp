//! Live-kernel checks of the asynchronous FIB writer (issue #266): a real
//! [`FibManager`] over a real [`FibWriter`], read back with `ip route`.
//!
//! The writer keeps one pending operation per prefix. These tests require that
//! to leave the kernel as applying every operation in order would, and as the
//! last operation intends: a unicast route, a null route (RFC 7999), or no
//! route.
//!
//! On a current-thread runtime the writer task cannot run between two calls
//! with no `.await` between them, so the coalescing is deterministic.
//!
//! They add and delete real routes, so they are `#[ignore]`d and must run in a
//! disposable network namespace with `CAP_NET_ADMIN` and `iproute2`, one at a
//! time (`--test-threads=1`). CI does not run them; see `TESTING.md`.

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    process::Command,
    time::{Duration, Instant},
};

use ironbgp_rib::{BestPathChange, RouteBuilder, oracle::NextHopOracle};
use ironbgp_sys::{FibWriter, KernelFib};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin};

use super::{ApplyFibChange, DaemonOracle, FibManager, InstallSlot, KernelResolver};

const SLOT: InstallSlot = InstallSlot {
    table: TABLE,
    metric: METRIC,
    resolving_table: TABLE,
};

const TABLE: u32 = 254;
const METRIC: u32 = 20;
const LINK: &str = "ironbgptest266";

fn ip(args: &[&str]) -> String {
    let out = Command::new("ip").args(args).output().expect("run ip");
    assert!(
        out.status.success(),
        "ip {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Creates the interface the gateways are on, after refusing to touch a
/// namespace with a real interface up.
fn setup() {
    for line in ip(&["-o", "link", "show", "up"]).lines() {
        let name = line.split(": ").nth(1).unwrap_or_default();
        assert!(
            name == "lo" || name.starts_with("ironbgptest"),
            "refusing to modify routes: interface {name:?} is up; run in a \
             disposable network namespace"
        );
    }
    if Command::new("ip")
        .args(["link", "show", LINK])
        .output()
        .expect("run ip")
        .status
        .success()
    {
        return;
    }
    ip(&["link", "add", LINK, "type", "dummy"]);
    ip(&["link", "set", LINK, "up"]);
    ip(&["addr", "add", "10.66.0.1/24", "dev", LINK]);
    ip(&["-6", "addr", "add", "fd66::1/64", "dev", LINK, "nodad"]);
}

/// The BGP routes the kernel holds for one prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kernel {
    Absent,
    Via(String),
    Blackhole,
    /// Anything else, including two routes at once.
    Other(String),
}

fn kernel(family: &str, prefix: &str) -> Kernel {
    let out = ip(&[family, "route", "show", "exact", prefix, "proto", "bgp"]);
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    match lines.as_slice() {
        [] => Kernel::Absent,
        [line] if line.starts_with("blackhole") => Kernel::Blackhole,
        [line] => line
            .split_whitespace()
            .skip_while(|w| *w != "via")
            .nth(1)
            .map_or_else(|| Kernel::Other(out.clone()), |gw| Kernel::Via(gw.into())),
        _ => Kernel::Other(out),
    }
}

/// One call on the FIB port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// A best path via the first or second gateway.
    Announce(u8),
    Withdraw,
    Blackhole,
    WithdrawBlackhole,
}

const EVERY_OP: [Op; 5] = [
    Op::Announce(1),
    Op::Announce(2),
    Op::Withdraw,
    Op::Blackhole,
    Op::WithdrawBlackhole,
];

trait Family {
    const FLAG: &'static str;
    /// A prefix of its own for each case.
    fn prefix(case: usize) -> String;
    fn gateway(n: u8) -> String;
    /// A host inside [`prefix`](Self::prefix).
    fn inside(case: usize) -> String;
    /// A subnet that is not on the link, and a host inside it.
    const BEHIND: &'static str;
    const BEHIND_HOST: &'static str;
    /// Announces `prefix` with `next_hop` as NEXT_HOP.
    fn apply_via(fib: &FibManager, prefix: &str, next_hop: &str);
    fn apply(fib: &FibManager, prefix: &str, op: Op);
}

struct V4;
struct V6;

impl Family for V4 {
    const FLAG: &'static str = "-4";
    const BEHIND: &'static str = "192.0.2.0/24";
    const BEHIND_HOST: &'static str = "192.0.2.10";

    fn inside(case: usize) -> String {
        format!("198.{}.{}.10", 18 + case / 256, case % 256)
    }

    fn apply_via(fib: &FibManager, prefix: &str, next_hop: &str) {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V4(next_hop.parse().unwrap()))
            .build();
        fib.apply_v4(BestPathChange::Announced(nlri, route));
    }

    fn prefix(case: usize) -> String {
        format!("198.{}.{}.0/24", 18 + case / 256, case % 256)
    }

    fn gateway(n: u8) -> String {
        format!("10.66.0.{}", 1 + n)
    }

    fn apply(fib: &FibManager, prefix: &str, op: Op) {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        match op {
            Op::Announce(n) => {
                let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
                    .next_hop(NextHop::V4(Self::gateway(n).parse().unwrap()))
                    .build();
                fib.apply_v4(BestPathChange::Announced(nlri, route));
            }
            Op::Withdraw => fib.apply_v4(BestPathChange::Withdrawn(nlri)),
            Op::Blackhole => fib.apply_blackhole_v4(nlri),
            Op::WithdrawBlackhole => fib.withdraw_blackhole_v4(nlri),
        }
    }
}

impl Family for V6 {
    const FLAG: &'static str = "-6";
    const BEHIND: &'static str = "fd00:c2::/64";
    const BEHIND_HOST: &'static str = "fd00:c2::10";

    fn inside(case: usize) -> String {
        format!("2001:db8:{case:x}::10")
    }

    fn apply_via(fib: &FibManager, prefix: &str, next_hop: &str) {
        let nlri: Nlri<Ipv6Addr> = prefix.parse().unwrap();
        let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V6(next_hop.parse().unwrap()))
            .build();
        fib.apply_v6(BestPathChange::Announced(nlri, route));
    }

    fn prefix(case: usize) -> String {
        format!("2001:db8:{case:x}::/48")
    }

    fn gateway(n: u8) -> String {
        format!("fd66::{}", 1 + n)
    }

    fn apply(fib: &FibManager, prefix: &str, op: Op) {
        let nlri: Nlri<Ipv6Addr> = prefix.parse().unwrap();
        match op {
            Op::Announce(n) => {
                let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
                    .next_hop(NextHop::V6(Self::gateway(n).parse().unwrap()))
                    .build();
                fib.apply_v6(BestPathChange::Announced(nlri, route));
            }
            Op::Withdraw => fib.apply_v6(BestPathChange::Withdrawn(nlri)),
            Op::Blackhole => fib.apply_blackhole_v6(nlri),
            Op::WithdrawBlackhole => fib.withdraw_blackhole_v6(nlri),
        }
    }
}

/// What the last operation of a sequence asks of the kernel.
fn intended<F: Family>(op: Op) -> Kernel {
    match op {
        Op::Announce(n) => Kernel::Via(F::gateway(n)),
        Op::Blackhole => Kernel::Blackhole,
        Op::Withdraw | Op::WithdrawBlackhole => Kernel::Absent,
    }
}

/// Returns once the writer has made every call queued so far.
///
/// The writer takes all that is pending at once, writes it in no particular
/// order, and only then takes more. So a first marker in the kernel shows that
/// everything queued before it has been taken, in its batch or an earlier
/// one, and a second, queued after that, is written after the whole of that
/// batch.
async fn settle(fib: &FibManager) {
    marker::<V4>(fib).await;
    marker::<V4>(fib).await;
}

/// Queues a route of its own and waits until the kernel has it. By then every
/// call of an earlier batch has returned, and what the daemon does after a
/// call, such as publishing the gauge, is done for all of them.
async fn marker<F: Family>(fib: &FibManager) {
    static MARKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = MARKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let marker = if F::FLAG == "-4" {
        format!("100.{}.{}.0/24", 64 + n / 256, n % 256)
    } else {
        format!("fd00:64:{n:x}::/48")
    };
    F::apply(fib, &marker, Op::Blackhole);
    let deadline = Instant::now() + Duration::from_secs(5);
    while kernel(F::FLAG, &marker) != Kernel::Blackhole {
        assert!(Instant::now() < deadline, "the FIB writer did not settle");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// A manager that resolves against the main table, as the daemon does with the
/// default `next_hop_table`. Returns once the table has been read.
async fn manager() -> FibManager {
    setup();
    let (kernel, _changes) = KernelFib::new(TABLE);
    let resolver = KernelResolver {
        oracle: kernel.oracle(),
        slot: SLOT,
    };
    let mut status = kernel.status();
    tokio::spawn(kernel.spawn());
    status
        .wait_for(|s| s.health().is_ready())
        .await
        .expect("the table is read");
    FibManager::new(
        FibWriter::new(TABLE, METRIC).expect("netlink socket"),
        resolver,
    )
}

/// Issue #266 as reported: a unicast route, then a null route that is released
/// before the writer runs.
async fn released_before_written<F: Family>(case: usize) {
    let fib = manager().await;
    let prefix = F::prefix(case);
    F::apply(&fib, &prefix, Op::Announce(1));
    settle(&fib).await;
    assert_eq!(kernel(F::FLAG, &prefix), intended::<F>(Op::Announce(1)));

    F::apply(&fib, &prefix, Op::Blackhole);
    F::apply(&fib, &prefix, Op::WithdrawBlackhole);
    settle(&fib).await;
    assert_eq!(kernel(F::FLAG, &prefix), Kernel::Absent);
}

/// The reverse: a null route, replaced by a unicast route that is withdrawn
/// before the writer runs.
async fn unicast_withdrawn_before_written<F: Family>(case: usize) {
    let fib = manager().await;
    let prefix = F::prefix(case);
    F::apply(&fib, &prefix, Op::Blackhole);
    settle(&fib).await;
    assert_eq!(kernel(F::FLAG, &prefix), Kernel::Blackhole);

    F::apply(&fib, &prefix, Op::WithdrawBlackhole);
    F::apply(&fib, &prefix, Op::Announce(1));
    F::apply(&fib, &prefix, Op::Withdraw);
    settle(&fib).await;
    assert_eq!(kernel(F::FLAG, &prefix), Kernel::Absent);
}

/// Every starting state, then every pair of operations: written one at a time,
/// and coalesced. Both must leave what the second operation intends.
async fn every_pair_of_operations<F: Family>(first_case: usize) {
    let fib = manager().await;
    let starts = [None, Some(Op::Announce(1)), Some(Op::Blackhole)];
    let mut case = first_case;
    let mut wrong = Vec::new();
    for start in starts {
        for first in EVERY_OP {
            for second in EVERY_OP {
                for coalesced in [false, true] {
                    case += 1;
                    let prefix = F::prefix(case);
                    if let Some(op) = start {
                        F::apply(&fib, &prefix, op);
                        settle(&fib).await;
                    }
                    F::apply(&fib, &prefix, first);
                    if !coalesced {
                        settle(&fib).await;
                    }
                    F::apply(&fib, &prefix, second);
                    settle(&fib).await;
                    let got = kernel(F::FLAG, &prefix);
                    if got != intended::<F>(second) {
                        wrong.push(format!(
                            "start {start:?}, {first:?}, {second:?}, coalesced={coalesced}: \
                             {got:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Issue #299: a NEXT_HOP reached through a gateway. RFC 4271 §5.1.3 takes the
/// immediate next hop from the route that resolves NEXT_HOP, so the kernel
/// route carries that route's gateway, not NEXT_HOP.
async fn next_hop_behind_a_gateway_is_installed<F: Family>(case: usize) {
    setup();
    // A static route to NEXT_HOP through a neighbour on the link.
    ip(&[
        F::FLAG,
        "route",
        "replace",
        F::BEHIND,
        "via",
        &F::gateway(8),
    ]);
    let fib = manager().await;
    let prefix = F::prefix(case);
    F::apply_via(&fib, &prefix, F::BEHIND_HOST);
    settle(&fib).await;
    assert_eq!(kernel(F::FLAG, &prefix), Kernel::Via(F::gateway(8)));
}

/// The resolving route moves to another gateway while `NEXT_HOP`, and so the
/// best path, stand (RFC 4271 §9.1.2); then it goes and comes back.
async fn a_moved_gateway_is_followed<F: Family>(case: usize) {
    setup();
    ip(&[
        F::FLAG,
        "route",
        "replace",
        F::BEHIND,
        "via",
        &F::gateway(8),
    ]);
    let (kernel_fib, mut changes) = KernelFib::new(TABLE);
    let resolver = KernelResolver {
        oracle: kernel_fib.oracle(),
        slot: SLOT,
    };
    let mut status = kernel_fib.status();
    tokio::spawn(kernel_fib.spawn());
    status
        .wait_for(|s| s.health().is_ready())
        .await
        .expect("the table is read");
    let fib = std::sync::Arc::new(FibManager::new(
        FibWriter::new(TABLE, METRIC).expect("netlink socket"),
        resolver,
    ));
    let told = std::sync::Arc::clone(&fib);
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            told.on_routing_change();
        }
    });
    let prefix = F::prefix(case);
    F::apply_via(&fib, &prefix, F::BEHIND_HOST);

    let becomes = |expected: Kernel| {
        let prefix = prefix.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            while kernel(F::FLAG, &prefix) != expected {
                assert!(
                    Instant::now() < deadline,
                    "{prefix}: {:?}, expected {expected:?}",
                    kernel(F::FLAG, &prefix)
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    becomes(Kernel::Via(F::gateway(8))).await;
    ip(&[
        F::FLAG,
        "route",
        "replace",
        F::BEHIND,
        "via",
        &F::gateway(9),
    ]);
    becomes(Kernel::Via(F::gateway(9))).await;
    ip(&[F::FLAG, "route", "del", F::BEHIND]);
    becomes(Kernel::Absent).await;
    ip(&[F::FLAG, "route", "add", F::BEHIND, "via", &F::gateway(8)]);
    becomes(Kernel::Via(F::gateway(8))).await;
}

/// Issue #299, RFC 4271 §9.1.2: a route for the very prefix that resolves its
/// `NEXT_HOP`, at the same metric, is not selected, and the writer does not
/// write it. The resolving route is not at risk either way: the writer adds
/// with exclusive creation, which the kernel would refuse there (see
/// `DECISIONS.md`, ADR-009).
async fn a_route_for_its_resolvers_slot_is_not_written<F: Family>(case: usize) {
    setup();
    let prefix = F::prefix(case);
    let metric = METRIC.to_string();
    ip(&[
        F::FLAG,
        "route",
        "replace",
        &prefix,
        "via",
        &F::gateway(8),
        "metric",
        &metric,
        "proto",
        "ospf",
    ]);
    let next_hop = F::inside(case);
    let (kernel_fib, _changes) = KernelFib::new(TABLE);
    let oracle = DaemonOracle(kernel_fib.oracle(), Some(SLOT));
    let mut status = kernel_fib.status();
    let resolver = KernelResolver {
        oracle: kernel_fib.oracle(),
        slot: SLOT,
    };
    tokio::spawn(kernel_fib.spawn());
    status
        .wait_for(|s| s.health().is_ready())
        .await
        .expect("the table is read");

    let (address, len) = prefix.split_once('/').expect("a prefix");
    let nh: std::net::IpAddr = next_hop.parse().unwrap();
    let nh = match nh {
        std::net::IpAddr::V4(a) => NextHop::V4(a),
        std::net::IpAddr::V6(a) => NextHop::V6(a),
    };
    assert!(oracle.is_reachable(&nh));
    assert!(!oracle.is_resolvable_for(&nh, address.parse().unwrap(), len.parse().unwrap()));

    let fib = FibManager::new(
        FibWriter::new(TABLE, METRIC).expect("netlink socket"),
        resolver,
    );
    F::apply_via(&fib, &prefix, &next_hop);
    settle(&fib).await;
    let routes = ip(&[F::FLAG, "route", "show", "exact", &prefix]);
    assert!(
        routes.contains("proto ospf") && !routes.contains("proto bgp"),
        "{routes}"
    );
}

/// RFC 4271 §9.1.2 excludes a route that "would become unresolvable if [it]
/// was installed in the routing table". Installed into another table than the
/// one next hops are resolved in, a route covering its own `NEXT_HOP` more
/// specifically leaves that resolution alone: it is selected and installed.
async fn a_route_installed_beside_the_resolving_table_is_written<F: Family>() {
    const INSTALL: u32 = 100;
    setup();
    ip(&[
        F::FLAG,
        "route",
        "replace",
        F::BEHIND,
        "via",
        &F::gateway(8),
    ]);
    let slot = InstallSlot {
        table: INSTALL,
        metric: METRIC,
        resolving_table: TABLE,
    };
    let (kernel_fib, _changes) = KernelFib::new(TABLE);
    let oracle = DaemonOracle(kernel_fib.oracle(), Some(slot));
    let resolver = KernelResolver {
        oracle: kernel_fib.oracle(),
        slot,
    };
    let mut status = kernel_fib.status();
    tokio::spawn(kernel_fib.spawn());
    status
        .wait_for(|s| s.health().is_ready())
        .await
        .expect("the table is read");

    // A host route to NEXT_HOP itself.
    let host: std::net::IpAddr = F::BEHIND_HOST.parse().unwrap();
    let (nh, len) = match host {
        std::net::IpAddr::V4(a) => (NextHop::V4(a), 32),
        std::net::IpAddr::V6(a) => (NextHop::V6(a), 128),
    };
    assert!(oracle.is_resolvable_for(&nh, host, len));

    let fib = FibManager::new(
        FibWriter::new(INSTALL, METRIC).expect("netlink socket"),
        resolver,
    );
    let prefix = format!("{host}/{len}");
    F::apply_via(&fib, &prefix, F::BEHIND_HOST);
    let installed = || {
        let out = Command::new("ip")
            .args([F::FLAG, "route", "show", "table", "100", "proto", "bgp"])
            .output()
            .expect("run ip");
        String::from_utf8(out.stdout).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !installed().contains(&format!("via {} ", F::gateway(8))) {
        assert!(Instant::now() < deadline, "not installed: {}", installed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Resolution is what it was, so the route stays selected.
    assert!(oracle.is_resolvable_for(&nh, host, len));
    assert_eq!(
        kernel(F::FLAG, &prefix),
        Kernel::Absent,
        "main is untouched"
    );
    F::apply(&fib, &prefix, Op::Withdraw);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !installed().is_empty() {
        assert!(Instant::now() < deadline, "not removed: {}", installed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A device route of universe scope, as some routing daemons install: the
/// kernel takes a gateway on it only as on-link.
async fn next_hop_on_a_universe_scope_device_route_is_installed(case: usize) {
    setup();
    ip(&[
        "route",
        "replace",
        "198.51.100.0/24",
        "dev",
        LINK,
        "scope",
        "global",
    ]);
    let fib = manager().await;
    let prefix = V4::prefix(case);
    V4::apply_via(&fib, &prefix, "198.51.100.10");
    settle(&fib).await;
    assert_eq!(kernel("-4", &prefix), Kernel::Via("198.51.100.10".into()));
}

/// An interior protocol commonly routes through a link-local gateway; the
/// interface comes with it.
async fn next_hop_behind_a_link_local_gateway_is_installed<F: Family>(case: usize) {
    setup();
    let via: &[&str] = if F::FLAG == "-4" {
        &["via", "inet6", "fe80::9", "dev", LINK]
    } else {
        &["via", "fe80::9", "dev", LINK]
    };
    ip(&[&[F::FLAG, "route", "replace", F::BEHIND], via].concat());
    let fib = manager().await;
    let prefix = F::prefix(case);
    F::apply_via(&fib, &prefix, F::BEHIND_HOST);
    settle(&fib).await;
    let routes = ip(&[F::FLAG, "route", "show", "exact", &prefix, "proto", "bgp"]);
    assert!(routes.contains("fe80::9 dev"), "{routes}");
}

/// The kernel keeps the old route when it refuses a replacement; that route
/// would forward to a next hop no longer selected. A link-local `NEXT_HOP`
/// with no interface is refused.
async fn a_refused_replacement_removes_the_superseded_route(case: usize) {
    let fib = manager().await;
    let prefix = V6::prefix(case);
    V6::apply_via(&fib, &prefix, &V6::gateway(1));
    settle(&fib).await;
    assert_eq!(kernel("-6", &prefix), Kernel::Via(V6::gateway(1)));
    V6::apply_via(&fib, &prefix, "fe80::9");
    settle(&fib).await;
    assert_eq!(kernel("-6", &prefix), Kernel::Absent);
}

/// Another source holds the prefix at the writer's metric: nothing happens to
/// its route, and the BGP route installs once it has gone.
async fn another_sources_route_is_waited_out<F: Family>(case: usize) {
    setup();
    let prefix = F::prefix(case);
    let metric = METRIC.to_string();
    ip(&[
        F::FLAG,
        "route",
        "replace",
        &prefix,
        "via",
        &F::gateway(9),
        "metric",
        &metric,
        "proto",
        "static",
    ]);
    let theirs = ip(&[F::FLAG, "route", "show", "exact", &prefix]);
    let fib = manager().await;
    for op in [
        Op::Announce(1),
        Op::Announce(2),
        Op::Blackhole,
        Op::Withdraw,
        Op::Announce(1),
    ] {
        F::apply(&fib, &prefix, op);
        settle(&fib).await;
        assert_eq!(
            ip(&[F::FLAG, "route", "show", "exact", &prefix]),
            theirs,
            "{op:?}"
        );
    }
    ip(&[F::FLAG, "route", "del", &prefix, "proto", "static"]);
    let deadline = Instant::now() + Duration::from_secs(40);
    while kernel(F::FLAG, &prefix) != Kernel::Via(F::gateway(1)) {
        assert!(Instant::now() < deadline, "{prefix} was not installed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the
/// next hop." The next hop is a neighbour's address, then one of ours, then the
/// neighbour's again; and one behind a gateway does the same with it.
async fn an_address_of_this_host_is_never_a_gateway<F: Family>(case: usize) {
    setup();
    let assigned = F::gateway(40);
    let own = format!("{assigned}/{}", if F::FLAG == "-4" { 32 } else { 128 });
    ip(&[
        F::FLAG,
        "route",
        "replace",
        F::BEHIND,
        "via",
        &assigned,
        "dev",
        LINK,
    ]);
    // Reads the table with that route in it.
    let fib = manager().await;
    let (direct, behind) = (F::prefix(case), F::prefix(case + 1));
    F::apply_via(&fib, &direct, &assigned);
    F::apply_via(&fib, &behind, F::BEHIND_HOST);
    settle(&fib).await;
    for prefix in [&direct, &behind] {
        assert_eq!(kernel(F::FLAG, prefix), Kernel::Via(assigned.clone()));
    }
    for _ in 0..2 {
        let mut add = vec![F::FLAG, "addr", "add", &own, "dev", LINK];
        if F::FLAG == "-6" {
            add.push("nodad");
        }
        ip(&add);
        until(F::FLAG, &direct, &Kernel::Absent, &fib).await;
        until(F::FLAG, &behind, &Kernel::Absent, &fib).await;
        // Announced while it is ours: still nothing.
        F::apply_via(&fib, &direct, &assigned);
        settle(&fib).await;
        assert_eq!(kernel(F::FLAG, &direct), Kernel::Absent);

        ip(&[F::FLAG, "addr", "del", &own, "dev", LINK]);
        let via = Kernel::Via(assigned.clone());
        until(F::FLAG, &direct, &via, &fib).await;
        until(F::FLAG, &behind, &via, &fib).await;
    }
    ip(&[F::FLAG, "route", "del", F::BEHIND]);
}

/// Issue #184: a link goes down, and the kernel drops the routes through it,
/// the daemon's own included. When it is back, so are they: for that the daemon
/// has to have noticed, and for IPv4 the kernel says nothing.
async fn routes_come_back_with_their_link<F: Family>(case: usize) {
    setup();
    let link = format!("ironbgptest{case}");
    let (address, gateway) = if F::FLAG == "-4" {
        (format!("10.{case}.7.1/24"), format!("10.{case}.7.2"))
    } else {
        (format!("fd84:{case}::1/64"), format!("fd84:{case}::2"))
    };
    // The kernel removes IPv6 addresses with the link, but not IPv4 ones.
    let up = || {
        ip(&["link", "set", &link, "up"]);
        ip(&[F::FLAG, "addr", "replace", &address, "dev", &link]);
    };
    ip(&["link", "add", &link, "type", "dummy"]);
    up();
    let (kernel_fib, mut changes) = KernelFib::new(TABLE);
    let oracle = kernel_fib.oracle();
    let resolver = KernelResolver {
        oracle: kernel_fib.oracle(),
        slot: SLOT,
    };
    let mut status = kernel_fib.status();
    tokio::spawn(kernel_fib.spawn());
    status
        .wait_for(|s| s.health().is_ready())
        .await
        .expect("the table is read");
    let fib = std::sync::Arc::new(FibManager::new(
        FibWriter::new(TABLE, METRIC).expect("netlink socket"),
        resolver,
    ));
    let told = std::sync::Arc::clone(&fib);
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            told.on_routing_change();
        }
    });
    let prefix = F::prefix(case);
    F::apply_via(&fib, &prefix, &gateway);
    settle(&fib).await;
    let installed = Kernel::Via(gateway.clone());
    assert_eq!(kernel(F::FLAG, &prefix), installed);

    ip(&["link", "set", &link, "down"]);
    assert_eq!(kernel(F::FLAG, &prefix), Kernel::Absent);
    let reaches = || match gateway.parse().unwrap() {
        std::net::IpAddr::V4(a) => oracle.is_v4_reachable(a),
        std::net::IpAddr::V6(a) => oracle.is_v6_reachable(a),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while reaches() {
        assert!(Instant::now() < deadline, "{gateway} still reachable");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    settle(&fib).await;

    up();
    let deadline = Instant::now() + Duration::from_secs(5);
    while kernel(F::FLAG, &prefix) != installed {
        assert!(Instant::now() < deadline, "{prefix} did not come back");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    ip(&["link", "del", &link]);
}

/// Tells the writer of routing changes, as the event loop does, until the
/// kernel holds `want` for `prefix`.
async fn until(family: &str, prefix: &str, want: &Kernel, fib: &FibManager) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while kernel(family, prefix) != *want {
        assert!(Instant::now() < deadline, "{prefix}: not {want:?}");
        fib.on_routing_change();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// [`settle`] waits for what was queued while the writer was busy with an
/// earlier batch, which the writer takes together with a marker queued next.
async fn settle_waits_for_what_a_busy_writer_was_given() {
    let fib = manager().await;
    for round in 0..5 {
        let case = |n: usize| 200 + round * 40 + n;
        for n in 0..20 {
            V4::apply(&fib, &V4::prefix(case(n)), Op::Announce(1));
        }
        // The writer takes these, and waits for the kernel's first reply.
        tokio::task::yield_now().await;
        for n in 20..40 {
            V4::apply(&fib, &V4::prefix(case(n)), Op::Announce(1));
            V6::apply(&fib, &V6::prefix(case(n)), Op::Announce(1));
        }
        settle(&fib).await;
        // One look at all of them: the writer does not run meanwhile.
        for n in 20..40 {
            let (v4, v6) = (V4::prefix(case(n)), V6::prefix(case(n)));
            assert_eq!(kernel("-4", &v4), Kernel::Via(V4::gateway(1)), "{v4}");
            assert_eq!(kernel("-6", &v6), Kernel::Via(V6::gateway(1)), "{v6}");
        }
    }
}

/// Issue #323: the kernel route the daemon added for a learned route goes when
/// a route originated for its prefix displaces it, the originated one is not
/// installed, and the learned one is back once that is withdrawn. Both
/// families, from the daemon's state to the kernel.
async fn an_originated_route_removes_what_it_displaces() {
    let fib = std::sync::Arc::new(manager().await);
    let (via4, via6) = (V4::gateway(1), V6::gateway(1));
    let mut daemon = crate::daemon::originated_fib_tests::LearnedThenOriginated::new(
        fib.clone(),
        (via4.parse().unwrap(), via6.parse().unwrap()),
    );
    let held = || [kernel("-4", "10.0.0.0/8"), kernel("-6", "2001:db8:1::/48")];
    let learned = [Kernel::Via(via4), Kernel::Via(via6)];
    settle(&fib).await;
    assert_eq!(held(), learned);
    for _ in 0..2 {
        daemon.originate();
        settle(&fib).await;
        assert_eq!(held(), [Kernel::Absent, Kernel::Absent]);

        daemon.withdraw();
        settle(&fib).await;
        assert_eq!(held(), learned);
    }

    // Also leaves the namespace, which the other tests share, as it was.
    daemon.peer_withdraws();
    settle(&fib).await;
    assert_eq!(held(), [Kernel::Absent, Kernel::Absent]);
}

/// The BGP routes the kernel holds for one family.
fn bgp_routes(family: &str) -> usize {
    ip(&[family, "route", "show", "proto", "bgp"])
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

/// Issue #319: `ironbgpd_bgp_fib_routes_installed` is the number of routes the
/// daemon holds in the kernel, whatever became of each. After every step it is
/// compared with what `ip route` lists.
async fn the_installed_gauge_is_what_the_kernel_holds<F: Family>(case: usize) {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let metrics = recorder.snapshotter();
    // The writer task runs on this thread.
    let _recording = metrics::set_default_local_recorder(&recorder);
    let afi = if F::FLAG == "-4" { "ipv4" } else { "ipv6" };
    let gauge = || {
        let all = metrics.snapshot().into_vec();
        let found = all.into_iter().find_map(|(key, _, _, value)| {
            let key = key.key();
            (key.name() == "ironbgpd_bgp_fib_routes_installed"
                && key.labels().any(|l| l.value() == afi))
            .then_some(value)
        });
        match found {
            Some(metrics_util::debugging::DebugValue::Gauge(g)) => g.into_inner(),
            _ => 0.0,
        }
    };

    setup();
    let others = bgp_routes(F::FLAG);
    let (free, taken, unresolved) = (F::prefix(case), F::prefix(case + 1), F::prefix(case + 2));
    let metric = METRIC.to_string();
    let theirs = [
        F::FLAG,
        "route",
        "replace",
        "blackhole",
        &taken,
        "metric",
        &metric,
        "proto",
        "static",
    ];
    ip(&theirs);
    let fib = manager().await;

    let nowhere = if F::FLAG == "-4" {
        "203.0.113.9"
    } else {
        "2001:db8:ffff::9"
    };
    // The name, the prefix, and the calls made before the writer runs.
    // `None` announces a next hop that does not resolve.
    let steps: [(&str, &String, &[Option<Op>]); 18] = [
        ("a withdrawal of nothing", &free, &[Some(Op::Withdraw)]),
        ("installed", &free, &[Some(Op::Announce(1))]),
        ("blocked", &taken, &[Some(Op::Announce(1))]),
        ("the blocked one withdrawn", &taken, &[Some(Op::Withdraw)]),
        ("a blocked null route", &taken, &[Some(Op::Blackhole)]),
        ("it is released", &taken, &[Some(Op::WithdrawBlackhole)]),
        ("replaced", &free, &[Some(Op::Announce(2))]),
        ("unresolved", &unresolved, &[None]),
        (
            "the unresolved one withdrawn",
            &unresolved,
            &[Some(Op::Withdraw)],
        ),
        (
            "a null route over a unicast one",
            &free,
            &[Some(Op::Blackhole)],
        ),
        ("the null route again", &free, &[Some(Op::Blackhole)]),
        (
            "released and announced at once",
            &free,
            &[Some(Op::WithdrawBlackhole), Some(Op::Announce(1))],
        ),
        ("no longer resolved", &free, &[None]),
        ("resolved again", &free, &[Some(Op::Announce(1))]),
        ("withdrawn", &free, &[Some(Op::Withdraw)]),
        ("withdrawn again", &free, &[Some(Op::Withdraw)]),
        ("a null route", &free, &[Some(Op::Blackhole)]),
        ("released", &free, &[Some(Op::WithdrawBlackhole)]),
    ];
    let mut wrong = Vec::new();
    for (step, prefix, ops) in steps {
        for op in ops {
            match op {
                Some(op) => F::apply(&fib, prefix, *op),
                None => F::apply_via(&fib, prefix, nowhere),
            }
        }
        settle(&fib).await;
        // The kernel has the last marker before the writer has published it.
        // One of the other family shows that it has, and leaves this family's
        // count alone.
        if F::FLAG == "-4" {
            marker::<V6>(&fib).await;
        } else {
            marker::<V4>(&fib).await;
        }
        #[allow(clippy::cast_precision_loss)]
        let held = (bgp_routes(F::FLAG) - others) as f64;
        if (gauge() - held).abs() > f64::EPSILON {
            wrong.push(format!(
                "{step}: the gauge says {}, the kernel holds {held}",
                gauge()
            ));
        }
    }
    // The shutdown that removes every route, the markers included.
    fib.finish(crate::shutdown::ShutdownMode::Withdraw).await;
    if gauge() != 0.0 || bgp_routes(F::FLAG) != others {
        wrong.push(format!("withdrawn at shutdown: the gauge says {}", gauge()));
    }
    ip(&[
        F::FLAG,
        "route",
        "del",
        "blackhole",
        &taken,
        "proto",
        "static",
    ]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

macro_rules! kernel_test {
    ($name:ident, $body:expr) => {
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
        async fn $name() {
            $body.await;
        }
    };
}

kernel_test!(
    ipv4_next_hop_behind_a_gateway_is_installed,
    next_hop_behind_a_gateway_is_installed::<V4>(3)
);
kernel_test!(
    ipv6_next_hop_behind_a_gateway_is_installed,
    next_hop_behind_a_gateway_is_installed::<V6>(3)
);
kernel_test!(
    ipv4_address_of_this_host_is_never_a_gateway,
    an_address_of_this_host_is_never_a_gateway::<V4>(10)
);
kernel_test!(
    ipv6_address_of_this_host_is_never_a_gateway,
    an_address_of_this_host_is_never_a_gateway::<V6>(10)
);
kernel_test!(
    settling_waits_for_what_a_busy_writer_was_given,
    settle_waits_for_what_a_busy_writer_was_given()
);
kernel_test!(
    an_originated_route_removes_the_kernel_route_it_displaces,
    an_originated_route_removes_what_it_displaces()
);
kernel_test!(
    ipv4_installed_gauge_is_what_the_kernel_holds,
    the_installed_gauge_is_what_the_kernel_holds::<V4>(400)
);
kernel_test!(
    ipv6_installed_gauge_is_what_the_kernel_holds,
    the_installed_gauge_is_what_the_kernel_holds::<V6>(400)
);
kernel_test!(
    ipv4_routes_come_back_with_their_link,
    routes_come_back_with_their_link::<V4>(184)
);
kernel_test!(
    ipv6_routes_come_back_with_their_link,
    routes_come_back_with_their_link::<V6>(185)
);
kernel_test!(
    ipv4_moved_gateway_is_followed,
    a_moved_gateway_is_followed::<V4>(4)
);
kernel_test!(
    ipv6_moved_gateway_is_followed,
    a_moved_gateway_is_followed::<V6>(4)
);
kernel_test!(
    ipv4_resolver_of_its_own_next_hop_is_not_replaced,
    a_route_for_its_resolvers_slot_is_not_written::<V4>(5)
);
kernel_test!(
    ipv6_resolver_of_its_own_next_hop_is_not_replaced,
    a_route_for_its_resolvers_slot_is_not_written::<V6>(5)
);
kernel_test!(
    ipv4_route_installed_beside_the_resolving_table_is_written,
    a_route_installed_beside_the_resolving_table_is_written::<V4>()
);
kernel_test!(
    ipv6_route_installed_beside_the_resolving_table_is_written,
    a_route_installed_beside_the_resolving_table_is_written::<V6>()
);
kernel_test!(
    ipv4_universe_scope_device_route_resolves,
    next_hop_on_a_universe_scope_device_route_is_installed(6)
);
kernel_test!(
    ipv4_link_local_gateway_resolves,
    next_hop_behind_a_link_local_gateway_is_installed::<V4>(7)
);
kernel_test!(
    ipv6_link_local_gateway_resolves,
    next_hop_behind_a_link_local_gateway_is_installed::<V6>(7)
);
kernel_test!(
    ipv6_refused_replacement_removes_the_old_route,
    a_refused_replacement_removes_the_superseded_route(8)
);
kernel_test!(
    ipv4_another_sources_route_is_waited_out,
    another_sources_route_is_waited_out::<V4>(9)
);
kernel_test!(
    ipv6_another_sources_route_is_waited_out,
    another_sources_route_is_waited_out::<V6>(9)
);
kernel_test!(
    ipv4_released_blackhole_leaves_no_unicast_route,
    released_before_written::<V4>(1)
);
kernel_test!(
    ipv6_released_blackhole_leaves_no_unicast_route,
    released_before_written::<V6>(1)
);
kernel_test!(
    ipv4_withdrawn_unicast_leaves_no_null_route,
    unicast_withdrawn_before_written::<V4>(2)
);
kernel_test!(
    ipv6_withdrawn_unicast_leaves_no_null_route,
    unicast_withdrawn_before_written::<V6>(2)
);
kernel_test!(
    ipv4_every_pair_of_operations,
    every_pair_of_operations::<V4>(16)
);
kernel_test!(
    ipv6_every_pair_of_operations,
    every_pair_of_operations::<V6>(16)
);
