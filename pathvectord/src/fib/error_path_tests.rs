//! Failure paths of the kernel route writer that run without the kernel: a
//! route journal that stops being writable part-way through a batch, during
//! re-resolution, during cleanup or at shutdown, and next-hop resolution on
//! an empty table.
//!
//! The expectations come from the documented contracts, not from the code:
//!
//! - [`super::adopt_record`]: "No route is installed that cannot be recorded."
//! - [`super::process_batch`]: "Once one write cannot be recorded, the rest
//!   wait with it."
//! - `WriterTask::freeze`: "No kernel route is changed until the journal can
//!   be written; what is wanted is kept and applied then."
//! - [`FibManager::finish`]: with `Retain`, a prefix whose write "could not
//!   be made because the route journal cannot be written" is counted as
//!   unapplied; with `Withdraw`, a route that cannot be removed "is counted,
//!   and stays named in the route journal for the next start to remove".
//! - RFC 4271 §9.1.2: a route whose `NEXT_HOP` is unreachable is not
//!   resolvable. RFC 2545 §3 / RFC 4760 §3: a link-local next hop is on a
//!   link, so it is its own immediate next hop.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use pathvector_rib::{BestPathChange, RouteBuilder, oracle::NextHopOracle};
use pathvector_sys::{
    FibWrite, KernelFib,
    fib::{Change, ImmediateNextHop, Resolution, unrecorded},
};
use pathvector_types::{AsPath, NextHop, Nlri, Origin};

use super::{
    ApplyFibChange, DaemonOracle, FibManager, InstallSlot, Ipv6NextHop, KernelResolver,
    NextHopAsGateway, PendingV4, PendingV6, ResolveImmediate, RouteBook, captures, covers,
};
use crate::shutdown::{ShutdownMode, coordinator::KernelOutcome};

const SLOT: InstallSlot = InstallSlot {
    table: 254,
    metric: 20,
    resolving_table: 254,
};

/// A write that reached the kernel: the prefix, and the gateway if any.
type Write = (IpAddr, Option<IpAddr>);

/// A writer whose journal, writes and cleanup can each be broken.
#[derive(Clone, Default)]
struct Breakable {
    /// `prepare` cannot record.
    journal_broken: Arc<AtomicBool>,
    /// Every write cannot be recorded, though `prepare` can.
    writes_unrecorded: Arc<AtomicBool>,
    /// Every write fails with an ordinary kernel error.
    writes_fail: Arc<AtomicBool>,
    /// A failed removal is left for `cleanup`, which cannot record.
    unfinished: Arc<AtomicBool>,
    /// What reached the kernel: `(prefix, Some(gateway))` or `(prefix, None)`.
    written: Arc<Mutex<Vec<Write>>>,
    /// Write attempts, made or not.
    attempts: Arc<AtomicUsize>,
    recoveries: Arc<AtomicUsize>,
}

fn journal_full() -> io::Error {
    unrecorded(&io::ErrorKind::StorageFull.into())
}

impl Breakable {
    fn write(&self, dst: IpAddr, via: Option<IpAddr>) -> io::Result<()> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        if self.writes_unrecorded.load(Ordering::Relaxed) {
            return Err(journal_full());
        }
        if self.writes_fail.load(Ordering::Relaxed) {
            return Err(io::Error::other("netlink: ENETUNREACH"));
        }
        self.written.lock().unwrap().push((dst, via));
        Ok(())
    }

    fn written(&self) -> Vec<Write> {
        self.written.lock().unwrap().clone()
    }

    fn recoveries(&self) -> usize {
        self.recoveries.load(Ordering::Relaxed)
    }
}

impl FibWrite for Breakable {
    fn prepare(&self, _: &[Change]) -> io::Result<()> {
        if self.journal_broken.load(Ordering::Relaxed) {
            return Err(journal_full());
        }
        Ok(())
    }
    fn recover(&self) -> io::Result<()> {
        self.recoveries.fetch_add(1, Ordering::Relaxed);
        if self.journal_broken.load(Ordering::Relaxed)
            || self.writes_unrecorded.load(Ordering::Relaxed)
        {
            return Err(journal_full());
        }
        Ok(())
    }
    fn unfinished(&self) -> bool {
        self.unfinished.load(Ordering::Relaxed)
    }
    async fn cleanup(&self) -> io::Result<Vec<(IpAddr, u8)>> {
        Err(journal_full())
    }
    async fn install_v4(&self, dst: Ipv4Addr, _: u8, via: ImmediateNextHop) -> io::Result<()> {
        self.write(dst.into(), Some(via.gateway))
    }
    async fn withdraw_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
    async fn install_v6(&self, dst: Ipv6Addr, _: u8, via: ImmediateNextHop) -> io::Result<()> {
        self.write(dst.into(), Some(via.gateway))
    }
    async fn withdraw_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
    async fn install_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
    async fn withdraw_blackhole_v4(&self, dst: Ipv4Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
    async fn install_blackhole_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
    async fn withdraw_blackhole_v6(&self, dst: Ipv6Addr, _: u8) -> io::Result<()> {
        self.write(dst.into(), None)
    }
}

fn nlri4(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn nlri6(s: &str) -> Nlri<Ipv6Addr> {
    s.parse().unwrap()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn announce(fib: &FibManager, prefix: &str, next_hop: &str) {
    let route = RouteBuilder::new(nlri4(prefix), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(next_hop.parse().unwrap()))
        .build();
    fib.apply_v4(BestPathChange::Announced(nlri4(prefix), route));
}

async fn after(wait: Duration) {
    tokio::time::sleep(wait).await;
}

// ── A journal that breaks part-way ───────────────────────────────────────────

/// The batch was recorded, but the first write then cannot be: nothing else in
/// the batch is attempted, and every operation, IPv6 included, comes back
/// unwritten with the reason.
#[tokio::test]
async fn a_write_that_cannot_be_recorded_holds_back_the_rest_of_its_batch() {
    let writer = Breakable::default();
    writer.writes_unrecorded.store(true, Ordering::Relaxed);
    let v4: HashMap<_, _> = (1..=3)
        .map(|n| {
            (
                nlri4(&format!("100.64.{n}.0/24")),
                PendingV4::Install {
                    next_hop: "192.0.2.1".parse().unwrap(),
                },
            )
        })
        .collect();
    let v6: HashMap<_, _> = [(nlri6("2001:db8:1::/48"), PendingV6::Withdraw)].into();

    let mut book = RouteBook::default();
    let unwritten = super::process_batch(
        &writer,
        &NextHopAsGateway,
        &mut book,
        v4.clone(),
        v6.clone(),
    )
    .await;

    assert!(unwritten.why.is_some(), "the reason is kept");
    assert_eq!(unwritten.v4, v4, "every IPv4 operation waits");
    assert_eq!(unwritten.v6, v6, "and every IPv6 one");
    assert_eq!(
        writer.attempts.load(Ordering::Relaxed),
        1,
        "nothing after the first unrecordable write is attempted"
    );
    assert!(writer.written().is_empty());
}

/// Through the writer task: what waited is applied once the journal can be
/// written again.
#[tokio::test(start_paused = true)]
async fn writes_held_back_by_the_journal_are_applied_when_it_recovers() {
    let writer = Breakable::default();
    writer.writes_unrecorded.store(true, Ordering::Relaxed);
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    announce(&fib, "100.64.2.0/24", "192.0.2.1");
    after(Duration::from_secs(5)).await;
    assert!(writer.written().is_empty());
    assert!(writer.recoveries() >= 1, "the task froze and is retrying");

    writer.writes_unrecorded.store(false, Ordering::Relaxed);
    after(Duration::from_secs(31)).await;
    let mut written = writer.written();
    written.sort();
    assert_eq!(
        written,
        [
            (ip("100.64.1.0"), Some(ip("192.0.2.1"))),
            (ip("100.64.2.0"), Some(ip("192.0.2.1"))),
        ]
    );
}

/// A route the kernel refused is written again when the resolving table
/// changes. If that write cannot be recorded the task freezes like any other
/// write, and the route is installed once the journal recovers.
#[tokio::test(start_paused = true)]
async fn a_journal_failure_while_resolving_again_freezes_and_recovers() {
    let writer = Breakable::default();
    writer.writes_fail.store(true, Ordering::Relaxed);
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;
    assert!(writer.written().is_empty(), "refused by the kernel");
    assert_eq!(
        writer.recoveries(),
        0,
        "an ordinary failure does not freeze"
    );

    writer.writes_fail.store(false, Ordering::Relaxed);
    writer.writes_unrecorded.store(true, Ordering::Relaxed);
    fib.on_routing_change();
    after(Duration::from_millis(100)).await;
    assert!(writer.written().is_empty());
    after(Duration::from_secs(2)).await;
    assert!(writer.recoveries() >= 1, "the re-resolution froze the task");

    writer.writes_unrecorded.store(false, Ordering::Relaxed);
    after(Duration::from_secs(31)).await;
    assert_eq!(
        writer.written(),
        [(ip("100.64.1.0"), Some(ip("192.0.2.1")))]
    );
}

/// A removal left over for cleanup whose retry cannot be recorded freezes the
/// task: a change asked for meanwhile is written only once the journal is
/// found writable again.
#[tokio::test(start_paused = true)]
async fn a_cleanup_that_cannot_be_recorded_freezes_the_writer() {
    let writer = Breakable::default();
    writer.unfinished.store(true, Ordering::Relaxed);
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    // The cleanup is retried after a second, and fails; the journal is
    // tried again a second after that.
    after(Duration::from_millis(1500)).await;
    assert_eq!(writer.recoveries(), 0);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;
    assert!(writer.written().is_empty(), "nothing written while frozen");

    after(Duration::from_secs(1)).await;
    assert!(
        writer.recoveries() >= 1,
        "the cleanup failure froze the task"
    );
    assert_eq!(
        writer.written(),
        [(ip("100.64.1.0"), Some(ip("192.0.2.1")))]
    );
}

// ── Shutdown with an unwritable journal ──────────────────────────────────────

/// `Withdraw`: a removal that cannot be recorded is not made, every route is
/// counted as failed, and the next start removes them by the journal.
#[tokio::test(start_paused = true)]
async fn withdraw_at_shutdown_with_an_unwritable_journal_removes_nothing() {
    let writer = Breakable::default();
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    announce(&fib, "100.64.2.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;
    assert_eq!(writer.written().len(), 2);

    writer.journal_broken.store(true, Ordering::Relaxed);
    let outcome = fib.finish(ShutdownMode::Withdraw).await;

    assert_eq!(
        outcome,
        KernelOutcome::Withdrawn {
            removed: 0,
            failed: 2
        }
    );
    assert_eq!(writer.written().len(), 2, "no removal reached the kernel");
}

/// `Retain` while frozen: one more try at the journal; when it still cannot be
/// written, the installed route stays and what waited is counted unapplied.
#[tokio::test(start_paused = true)]
async fn retain_at_shutdown_while_frozen_counts_what_waited() {
    let writer = Breakable::default();
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;

    writer.journal_broken.store(true, Ordering::Relaxed);
    announce(&fib, "100.64.2.0/24", "192.0.2.1");
    announce(&fib, "100.64.3.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;
    let before = writer.recoveries();

    let outcome = fib.finish(ShutdownMode::Retain).await;

    assert_eq!(
        outcome,
        KernelOutcome::Retained {
            routes: 1,
            unapplied: 2
        }
    );
    assert_eq!(
        writer.recoveries(),
        before + 1,
        "one more try at the journal"
    );
    assert_eq!(writer.written().len(), 1);
}

/// `Retain` while frozen, with the journal writable again by then: what waited
/// is applied before the task ends.
#[tokio::test(start_paused = true)]
async fn retain_at_shutdown_applies_what_waited_if_the_journal_recovered() {
    let writer = Breakable::default();
    let fib = FibManager::new(writer.clone(), NextHopAsGateway);
    writer.journal_broken.store(true, Ordering::Relaxed);
    announce(&fib, "100.64.1.0/24", "192.0.2.1");
    after(Duration::from_millis(100)).await;
    assert!(writer.written().is_empty());

    writer.journal_broken.store(false, Ordering::Relaxed);
    let outcome = fib.finish(ShutdownMode::Retain).await;

    assert_eq!(
        outcome,
        KernelOutcome::Retained {
            routes: 1,
            unapplied: 0
        }
    );
    assert_eq!(
        writer.written(),
        [(ip("100.64.1.0"), Some(ip("192.0.2.1")))]
    );
}

// ── Start-up ─────────────────────────────────────────────────────────────────

/// With routes to install and no journal path, the writer is not handed back:
/// the operator is told how to fix it, `fib_install = false` among the ways.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn adopting_a_record_without_a_path_refuses_to_install() {
    // Opening a netlink socket needs no privilege; nothing is written.
    let writer = pathvector_sys::FibWriter::new(254, 20).expect("netlink socket");
    let Err(why) = super::adopt_record(writer, None).await else {
        panic!("a writer without a journal must not be usable");
    };
    assert!(why.contains("no path is configured"), "{why}");
    assert!(why.contains("(none)"), "{why}");
    assert!(why.contains("fib_install = false"), "{why}");
}

// ── Resolution on an empty table ─────────────────────────────────────────────

/// RFC 4271 §9.1.2: an unreachable `NEXT_HOP` is not resolvable, whatever the
/// route.
#[test]
fn an_unreachable_next_hop_is_not_resolvable() {
    let (kfib, _rx) = KernelFib::new(254);
    let oracle = DaemonOracle(kfib.oracle(), Some(SLOT));
    let next_hop = NextHop::V4(Ipv4Addr::new(192, 0, 2, 1));
    assert!(!oracle.is_resolvable_for(&next_hop, ip("198.51.100.0"), 24));
}

/// A link-local `NEXT_HOP` is on a link: resolvable with no route for it, and
/// no route written for any prefix can take its resolution over.
#[test]
fn a_link_local_next_hop_resolves_without_a_route() {
    let (kfib, _rx) = KernelFib::new(254);
    let oracle = DaemonOracle(kfib.oracle(), Some(SLOT));
    let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
    // Even a default route covering fe80::1 is not followed to reach it.
    assert!(oracle.is_resolvable_for(&NextHop::V6(link_local), ip("::"), 0));
    let global_unreachable = NextHop::V6WithLinkLocal {
        global: "2001:db8::1".parse().unwrap(),
        link_local,
    };
    assert!(oracle.is_resolvable_for(&global_unreachable, ip("2001:db8:5::"), 48));

    let attached = oracle.0.resolve_v6(link_local).unwrap();
    assert!(attached.route.is_none() && attached.attached);
    assert!(!captures(SLOT, &attached, ip("::"), 0, link_local.into()));
}

/// The writer's resolver: a global address that does not resolve but whose
/// link-local does is handed to the kernel as it stands; with no link-local
/// nothing is written. With no kernel table, `NEXT_HOP` is the gateway.
#[test]
fn the_writer_falls_back_to_the_global_address_beside_a_link_local() {
    let (kfib, _rx) = KernelFib::new(254);
    let resolver = Some(KernelResolver {
        oracle: kfib.oracle(),
        slot: SLOT,
    });
    let global: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let with_link_local = Ipv6NextHop {
        address: global,
        link_local: Some("fe80::1".parse().unwrap()),
    };
    let Some(Resolution { next_hop, .. }) = resolver.resolve_v6(with_link_local) else {
        panic!("resolved through its link-local address");
    };
    assert_eq!(next_hop, ImmediateNextHop::direct(global.into()));
    assert!(resolver.resolve_v6(Ipv6NextHop::from(global)).is_none());
    assert!(
        resolver
            .resolve_v6(Ipv6NextHop::from("fe80::2".parse::<Ipv6Addr>().unwrap()))
            .is_some()
    );
    assert_eq!(resolver.install_slot(), Some(SLOT));

    let none: Option<KernelResolver> = None;
    let Some(Resolution { next_hop, .. }) = none.resolve_v6(Ipv6NextHop::from(global)) else {
        panic!("taken as it stands");
    };
    assert_eq!(next_hop, ImmediateNextHop::direct(global.into()));
    assert_eq!(with_link_local.to_string(), "2001:db8::1");
}

/// A prefix of one family never covers an address of the other.
#[test]
fn a_prefix_does_not_cover_an_address_of_the_other_family() {
    assert!(!covers(ip("0.0.0.0"), 0, ip("::1")));
    assert!(!covers(ip("::"), 0, ip("192.0.2.1")));
}

/// With no global address (`::`), the route is written through the link-local.
#[tokio::test]
async fn an_unspecified_global_next_hop_is_installed_through_the_link_local() {
    let fib = FibManager::new(Breakable::default(), NextHopAsGateway);
    let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
    let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V6WithLinkLocal {
            global: Ipv6Addr::UNSPECIFIED,
            link_local,
        })
        .build();
    fib.apply_v6(BestPathChange::Announced(nlri6("2001:db8::/32"), route));
    assert_eq!(
        fib.pending_v6_snapshot()[&nlri6("2001:db8::/32")],
        PendingV6::Install {
            next_hop: Ipv6NextHop::from(link_local)
        }
    );
}
