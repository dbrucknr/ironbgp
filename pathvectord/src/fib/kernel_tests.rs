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

use pathvector_rib::{BestPathChange, RouteBuilder};
use pathvector_sys::FibWriter;
use pathvector_types::{AsPath, NextHop, Nlri, Origin};

use super::{ApplyFibChange, FibManager};

const TABLE: u32 = 254;
const METRIC: u32 = 20;
const LINK: &str = "pvtest266";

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
            name == "lo" || name.starts_with("pvtest"),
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
    fn apply(fib: &FibManager, prefix: &str, op: Op);
}

struct V4;
struct V6;

impl Family for V4 {
    const FLAG: &'static str = "-4";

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

/// Returns once the writer has made every call queued so far. The writer takes
/// what is pending and writes it before taking more, so a marker queued after
/// it has taken the rest is written after the rest.
async fn settle(fib: &FibManager) {
    static MARKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = MARKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let marker = format!("100.{}.{}.0/24", 64 + n / 256, n % 256);
    tokio::task::yield_now().await;
    V4::apply(fib, &marker, Op::Blackhole);
    let deadline = Instant::now() + Duration::from_secs(5);
    while kernel("-4", &marker) != Kernel::Blackhole {
        assert!(Instant::now() < deadline, "the FIB writer did not settle");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn manager() -> FibManager {
    setup();
    FibManager::new(FibWriter::new(TABLE, METRIC).expect("netlink socket"))
}

/// Issue #266 as reported: a unicast route, then a null route that is released
/// before the writer runs.
async fn released_before_written<F: Family>(case: usize) {
    let fib = manager();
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
    let fib = manager();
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
    let fib = manager();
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
