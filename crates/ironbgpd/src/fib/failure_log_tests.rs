//! Issue #651: however many routes the kernel does not take, or a peer's next
//! hops do not allow, each is counted, the first is logged at once and in
//! full, and the rest are summarised once a minute. Judged on the writer task
//! and `process_batch`, with a kernel that refuses.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ironbgp_rib::{BestPathChange, RouteBuilder};
use ironbgp_sys::FibWrite;
use ironbgp_sys::fib::{ImmediateNextHop, Resolution};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tracing::Level;
use tracing_subscriber::EnvFilter;

use super::failure_log::{Failed, Failure, FailureLog};
use super::{
    ApplyFibChange, FibManager, InstallSlot, Ipv6NextHop, NextHopAsGateway, PendingV4, PendingV6,
    ResolveImmediate, RouteBook,
};
use crate::daemon::family_gate::SUMMARY_INTERVAL;
use crate::daemon::mutants::{Mutant, activate};
use crate::log_capture::{Captured, Line, capture};
use crate::shutdown::ShutdownMode;

const FLOOD: u16 = 1000;
const NEXT_HOP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// A kernel that takes nothing: installs fail with `install`, and removals too
/// if `stuck`.
#[derive(Clone, Copy)]
struct Refusing {
    install: io::ErrorKind,
    stuck: bool,
}

const DENIED: Refusing = Refusing {
    install: io::ErrorKind::PermissionDenied,
    stuck: false,
};
const STUCK: Refusing = Refusing {
    stuck: true,
    ..DENIED
};
const TAKEN: Refusing = Refusing {
    install: io::ErrorKind::AlreadyExists,
    stuck: false,
};

impl Refusing {
    fn remove(self) -> io::Result<()> {
        if self.stuck {
            return Err(io::Error::other("stuck"));
        }
        Ok(())
    }
}

impl FibWrite for Refusing {
    fn held_prefixes(&self) -> Vec<(IpAddr, u8)> {
        let held = if self.stuck { FLOOD } else { 0 };
        (0..held)
            .map(|i| (prefix(i).prefix().ip().into(), 24))
            .collect()
    }
    async fn install_v4(&self, _: Ipv4Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
        Err(self.install.into())
    }
    async fn install_v6(&self, _: Ipv6Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
        Err(self.install.into())
    }
    async fn install_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        Err(self.install.into())
    }
    async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        Err(self.install.into())
    }
    async fn withdraw_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        self.remove()
    }
    async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        self.remove()
    }
    async fn withdraw_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        self.remove()
    }
    async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        self.remove()
    }
}

/// Resolves no next hop, because it is this host if `this_host`.
struct Unresolving {
    this_host: bool,
}

impl ResolveImmediate for Unresolving {
    fn resolve_v4(&self, _: Ipv4Addr) -> Option<Resolution> {
        None
    }
    fn resolve_v6(&self, _: Ipv6NextHop) -> Option<Resolution> {
        None
    }
    fn is_this_host(&self, _: IpAddr) -> bool {
        self.this_host
    }
    fn install_slot(&self) -> Option<InstallSlot> {
        None
    }
}

fn prefix(i: u16) -> Nlri<Ipv4Addr> {
    let [high, low] = i.to_be_bytes();
    Nlri::new(Ipv4Addr::new(20, high, low, 0), 24).unwrap()
}

fn prefix_v6(i: u16) -> Nlri<Ipv6Addr> {
    Nlri::new(Ipv6Addr::new(0x2001, 0xdb8, i, 0, 0, 0, 0, 0), 48).unwrap()
}

/// `counts` of `metric` by family and the other label.
type Counts = BTreeMap<(String, String), u64>;

/// Runs `f` on a paused clock, and returns what it added to
/// `ironbgpd_bgp_fib_failures_total` and to
/// `ironbgpd_bgp_fib_write_failures_total`.
fn counting(f: impl Future<Output = ()>) -> (Counts, Counts) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || runtime.block_on(f));
    let mut counts = [Counts::new(), Counts::new()];
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        let key = key.key();
        let (i, label) = match key.name() {
            "ironbgpd_bgp_fib_failures_total" => (0, "reason"),
            "ironbgpd_bgp_fib_write_failures_total" => (1, "op"),
            _ => continue,
        };
        let labels: BTreeMap<_, _> = key.labels().map(|l| (l.key(), l.value())).collect();
        assert_eq!(labels.len(), 2, "{labels:?}");
        let DebugValue::Counter(n) = value else {
            panic!("not a counter")
        };
        counts[i].insert((labels["afi"].to_owned(), labels[label].to_owned()), n);
    }
    let [failures, writes] = counts;
    (failures, writes)
}

fn counts<const N: usize>(of: [(&str, &str, u64); N]) -> Counts {
    of.map(|(afi, reason, n)| ((afi.to_owned(), reason.to_owned()), n))
        .into()
}

fn warnings(captured: &Captured) -> Vec<Line> {
    let mut lines = captured.lines();
    lines.retain(|l| l.level <= Level::WARN);
    lines
}

fn told(lines: &[Line]) -> Vec<(&str, &str, Option<&str>)> {
    lines
        .iter()
        .map(|l| {
            let field = |name| Line::field(l, name);
            (
                field("afi").unwrap(),
                field("reason").unwrap(),
                field("routes"),
            )
        })
        .collect()
}

/// One batch of a thousand routes of each family, then a minute.
async fn flood<R: ResolveImmediate>(
    writer: Refusing,
    resolver: R,
    v4: PendingV4,
    v6: PendingV6,
    captured: &Captured,
) {
    let mut book = RouteBook::default();
    let v4: HashMap<_, _> = (0..FLOOD).map(|i| (prefix(i), v4.clone())).collect();
    let v6: HashMap<_, _> = (0..FLOOD).map(|i| (prefix_v6(i), v6.clone())).collect();
    super::process_batch(&writer, &resolver, &mut book, v4, v6).await;
    book.log_due();
    assert_eq!(warnings(captured).len(), 2, "one line for each family");
    tokio::time::advance(SUMMARY_INTERVAL).await;
    book.log_due();
    book.log_rest();
}

fn install() -> (PendingV4, PendingV6) {
    let next_hop = Ipv6NextHop::from("2001:db8::1".parse::<Ipv6Addr>().unwrap());
    (
        PendingV4::Install { next_hop: NEXT_HOP },
        PendingV6::Install { next_hop },
    )
}

/// A thousand failures of each kind and family: the first is told of in full,
/// with the kernel's error, one summary has the other 999, and the metric has
/// all of them, as has the one that counts failed writes.
#[test]
fn a_flood_of_any_kind_is_one_line_and_one_summary_for_each_family() {
    let denied = "permission denied";
    let null = || (PendingV4::Blackhole, PendingV6::Blackhole);
    let withdraw = || (PendingV4::Withdraw, PendingV6::Withdraw);
    let withdraw_null = || (PendingV4::WithdrawBlackhole, PendingV6::WithdrawBlackhole);
    let cases = [
        (DENIED, install(), "refused", "install", denied),
        (
            TAKEN,
            install(),
            "blocked",
            "install",
            "entity already exists",
        ),
        (DENIED, null(), "blackhole", "blackhole", denied),
        (STUCK, withdraw(), "withdraw", "withdraw", "stuck"),
        (
            STUCK,
            withdraw_null(),
            "withdraw_blackhole",
            "withdraw_blackhole",
            "stuck",
        ),
    ];
    for (writer, (v4, v6), reason, op, error) in cases {
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let (failures, writes) = counting(flood(writer, NextHopAsGateway, v4, v6, &captured));
        let both = |label| counts([("ipv4", label, 1000), ("ipv6", label, 1000)]);
        assert_eq!(failures, both(reason));
        assert_eq!(writes, both(op));
        let lines = warnings(&captured);
        assert_eq!(
            told(&lines),
            [
                ("ipv4", reason, None),
                ("ipv6", reason, None),
                ("ipv4", reason, Some("999")),
                ("ipv6", reason, Some("999")),
            ]
        );
        let first = &lines[0];
        assert!(first.message.contains(&format!(": {error}; ")), "{first:?}");
        assert!(first.field("prefix").unwrap().ends_with(".0/24"));
        let next_hop = (op == "install").then_some("192.0.2.1");
        assert_eq!(first.field("next_hop"), next_hop);
        let gateway = (reason == "refused").then_some("192.0.2.1");
        assert_eq!(first.field("gateway"), gateway);
    }
}

/// RFC 4271 §5.1.3 and §9.1.2: a next hop that does not resolve, or is this
/// host. No write fails, so only the new metric has them.
#[test]
fn routes_whose_next_hop_does_not_allow_them_are_counted_and_bounded() {
    for (this_host, reason, says) in [
        (false, "unresolved", "next hop does not resolve apart from"),
        (true, "this_host", "next hop is this host itself"),
    ] {
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let (v4, v6) = install();
        let resolver = Unresolving { this_host };
        let (failures, writes) = counting(flood(DENIED, resolver, v4, v6, &captured));
        let expected = counts([("ipv4", reason, 1000), ("ipv6", reason, 1000)]);
        assert_eq!(failures, expected);
        assert_eq!(writes, Counts::new());
        let lines = warnings(&captured);
        assert_eq!(lines.len(), 4, "{lines:#?}");
        assert!(lines[0].message.starts_with(says), "{lines:#?}");
        assert_eq!(lines[0].field("next_hop"), Some("192.0.2.1"));
        assert_eq!(lines[2].field("routes"), Some("999"));
    }
}

/// A flood of refused routes does not hide the first of another kind.
#[test]
fn another_kind_has_its_own_first_line() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let run = async {
        let mut book = RouteBook::default();
        let mut batch: HashMap<_, _> = (0..FLOOD).map(|i| (prefix(i), install().0)).collect();
        super::process_batch(
            &STUCK,
            &NextHopAsGateway,
            &mut book,
            std::mem::take(&mut batch),
            HashMap::new(),
        )
        .await;
        batch.insert(prefix(0), PendingV4::Withdraw);
        super::process_batch(&STUCK, &NextHopAsGateway, &mut book, batch, HashMap::new()).await;
    };
    let (failures, _) = counting(run);
    let expected = counts([("ipv4", "refused", 1000), ("ipv4", "withdraw", 1)]);
    assert_eq!(failures, expected);
    let lines = warnings(&captured);
    assert_eq!(
        told(&lines),
        [("ipv4", "refused", None), ("ipv4", "withdraw", None)]
    );
}

fn announce(fib: &FibManager, routes: std::ops::Range<u16>) {
    for i in routes {
        let route = RouteBuilder::new(prefix(i), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(NEXT_HOP))
            .build();
        fib.apply_v4(BestPathChange::Announced(prefix(i), route));
    }
}

/// The writer task itself tells of a flood that is over, within its idle
/// check's 5 s of the minute, with nothing more failing.
#[test]
fn the_writer_task_writes_the_summary_when_nothing_more_fails() {
    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::fib=warn"));
    let run = async {
        let fib = FibManager::new(DENIED, NextHopAsGateway);
        announce(&fib, 0..FLOOD);
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(warnings(&captured).len(), 1);
        tokio::time::sleep(Duration::from_secs(7)).await;
        let lines = warnings(&captured);
        assert_eq!(told(&lines)[1..], [("ipv4", "refused", Some("999"))]);
    };
    let (failures, _) = counting(run);
    assert_eq!(failures, counts([("ipv4", "refused", 1000)]));
}

/// What no line has told of when the daemon stops is told of then, and so are
/// the routes it could not remove, in one line and one summary.
#[test]
fn the_writer_task_tells_of_the_rest_as_it_ends() {
    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::fib=warn"));
    let (failures, _) = counting(async {
        let fib = FibManager::new(STUCK, NextHopAsGateway);
        announce(&fib, 0..FLOOD);
        tokio::time::sleep(Duration::from_secs(1)).await;
        fib.finish(ShutdownMode::Withdraw).await;
    });
    let expected = counts([("ipv4", "refused", 1000), ("ipv4", "shutdown", 1000)]);
    assert_eq!(failures, expected);
    let lines = warnings(&captured);
    assert_eq!(
        told(&lines),
        [
            ("ipv4", "refused", None),
            ("ipv4", "shutdown", None),
            ("ipv4", "shutdown", Some("999")),
            ("ipv4", "refused", Some("999")),
        ]
    );

    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::fib=warn"));
    counting(async {
        let fib = FibManager::new(DENIED, NextHopAsGateway);
        announce(&fib, 0..FLOOD);
        tokio::time::sleep(Duration::from_secs(1)).await;
        fib.finish(ShutdownMode::Retain).await;
    });
    let lines = warnings(&captured);
    let expected = [("ipv4", "refused", None), ("ipv4", "refused", Some("999"))];
    assert_eq!(told(&lines), expected);
}

/// DEBUG has every route, once.
#[test]
fn debug_names_every_route() {
    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::fib::failure_log=debug"));
    let mut log = FailureLog::default();
    for i in 0..20 {
        log.report(
            "ipv4",
            &Failed {
                failure: Failure::LeftBehind,
                prefix: &prefix(i),
                next_hop: None,
                gateway: None,
                error: None,
            },
        );
    }
    let lines = captured.lines();
    let named: Vec<_> = lines.iter().map(|l| l.field("prefix").unwrap()).collect();
    let expected: Vec<_> = (0..20).map(|i| prefix(i).to_string()).collect();
    assert_eq!(named, expected);
    assert_eq!(warnings(&captured).len(), 1);
    assert_eq!(
        lines[1].message,
        "removing a route left by a previous run failed"
    );
}

/// Each mutant breaks the check that guards it, and only that.
#[test]
fn negative_controls_fail_their_checks() {
    let run = |mutant| {
        let _mutant = activate(mutant);
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let (failures, writes) = counting(async {
            let batch = (0..FLOOD).map(|i| (prefix(i), install().0)).collect();
            let mut book = RouteBook::default();
            super::process_batch(&DENIED, &NextHopAsGateway, &mut book, batch, HashMap::new())
                .await;
        });
        assert_eq!(writes, counts([("ipv4", "install", 1000)]));
        (warnings(&captured).len(), failures)
    };
    let all = counts([("ipv4", "refused", 1000)]);
    assert_eq!(run(Mutant::LinesUnbounded), (1000, all));
    assert_eq!(run(Mutant::FibFailureUncounted), (1, Counts::new()));
}

/// A flood that goes on past a minute is told of while it lasts: the failure
/// that finds the minute over writes the summary, itself included, and
/// nothing waits for a quiet moment.
#[test]
fn a_flood_that_goes_on_is_summarised_while_it_lasts() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut log = FailureLog::default();
    let refused = Failed {
        failure: Failure::Refused,
        prefix: &"192.0.2.0/24",
        next_hop: None,
        gateway: None,
        error: None,
    };
    counting(async {
        for _ in 0..10 {
            log.report("ipv4", &refused);
        }
        tokio::time::advance(SUMMARY_INTERVAL).await;
        log.report("ipv4", &refused);
        log.report("ipv4", &refused);
    });
    assert_eq!(
        told(&warnings(&captured)),
        [("ipv4", "refused", None), ("ipv4", "refused", Some("10"))]
    );
}

/// Routes a previous run left behind that the kernel does not let us remove,
/// here for want of `CAP_NET_ADMIN`: start-up goes on, each is counted, and
/// each family has its first in full and the rest in one summary at once,
/// since no later line will come. Judged through `adopt_record`.
#[cfg(target_os = "linux")]
#[test]
fn routes_left_behind_that_cannot_be_removed_are_counted_and_bounded() {
    use ironbgp_sys::fib::{Forwarding, OwnedRoute, RouteLedger};

    let may_change_routes = ironbgp_sys::capabilities::current()
        .expect("capget")
        .is_effective(ironbgp_sys::Capability::NetAdmin);
    if may_change_routes {
        // The kernel would take the removals: nothing to test.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fib.journal");
    let left: Vec<OwnedRoute> = (0..3)
        .flat_map(|i| {
            [
                (IpAddr::from(prefix(i).prefix().ip()), 24),
                (IpAddr::from(prefix_v6(i).prefix().ip()), 48),
            ]
        })
        .map(|(destination, prefix_len)| OwnedRoute {
            destination,
            prefix_len,
            table: 254,
            metric: 20,
            forwarding: Forwarding::Blackhole,
        })
        .collect();
    let scope = super::journal::kernel_scope();
    let (previous, _) = super::journal::FibJournal::open(&path, &scope).unwrap();
    previous.record(&left, &[]).unwrap();
    drop(previous);

    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::fib::failure_log=warn"));
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let writer = ironbgp_sys::FibWriter::new(254, 20).expect("netlink socket");
            assert!(super::adopt_record(writer, Some(&path)).await.is_ok());
        });
    });

    let mut lines = told(&warnings(&captured))
        .into_iter()
        .map(|(afi, reason, routes)| format!("{afi} {reason} {routes:?}"))
        .collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "ipv4 left_behind None",
            "ipv4 left_behind Some(\"2\")",
            "ipv6 left_behind None",
            "ipv6 left_behind Some(\"2\")",
        ]
    );
    let failures: u64 = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgpd_bgp_fib_failures_total")
        .map(|(.., value)| match value {
            DebugValue::Counter(n) => n,
            other => panic!("not a counter: {other:?}"),
        })
        .sum();
    assert_eq!(failures, 6);
}
