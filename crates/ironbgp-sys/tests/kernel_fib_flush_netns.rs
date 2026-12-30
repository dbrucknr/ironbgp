//! Live-kernel checks for issue #184: the IPv4 routes the kernel flushes
//! without `RTM_DELROUTE` must leave the snapshot.
//!
//! `fib_table_flush` (`net/ipv4/fib_trie.c`) notifies a route only if its
//! preferred source address was removed. It runs when a link goes down, when an
//! interface loses its last IPv4 address, and when a nexthop object is deleted.
//! What the kernel holds is read with `ip route`, not through the code under
//! test.
//!
//! These have a file, and so a namespace, of their own: a flush makes every
//! snapshot in the namespace resynchronize, which the tests of
//! `kernel_fib_netns.rs` that depend on one dump would see. Run them as that
//! file says:
//!
//! ```text
//! cargo test -p ironbgp-sys --test kernel_fib_flush_netns --no-run
//! sudo unshare --net -- <test binary> --ignored
//! ```

#![cfg(target_os = "linux")]

use std::{
    io::Write,
    net::{Ipv4Addr, Ipv6Addr},
    process::{Command, Stdio},
    sync::{Arc, RwLock},
    time::Duration,
};

use ironbgp_sys::{
    FibSnapshot, KernelFib, RT_TABLE_MAIN,
    fib::{FibStatus, ResyncBackoff},
};
use tokio::sync::watch;

/// Every interface these tests create starts with this.
const OWN_LINK_PREFIX: &str = "ibgpflush";

/// Runs `ip` with these arguments and returns what it printed.
fn ip(args: &str) -> String {
    let out = Command::new("ip")
        .args(args.split_whitespace())
        .output()
        .expect("run ip");
    assert!(
        out.status.success(),
        "ip {args}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Runs many `ip` commands in one process.
fn ip_batch(commands: &str) {
    let mut child = Command::new("ip")
        .args(["-batch", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("run ip -batch");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(commands.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success(), "ip -batch");
}

/// An up dummy interface with these addresses. Panics if any interface other
/// than `lo` and ours is up, which suggests this is not a disposable namespace.
fn dummy(name: &str, addresses: &[&str]) {
    assert!(name.starts_with(OWN_LINK_PREFIX));
    for line in ip("-o link show up").lines() {
        let other = line.split(':').nth(1).unwrap_or_default().trim();
        assert!(
            other == "lo" || other.starts_with(OWN_LINK_PREFIX),
            "refusing to change links: interface {other:?} is up (run under `unshare --net`)"
        );
    }
    ip(&format!("link add {name} type dummy"));
    ip(&format!("link set {name} up"));
    for address in addresses {
        let nodad = if address.contains(':') { "nodad" } else { "" };
        ip(&format!("addr add {address} dev {name} {nodad}"));
    }
}

/// Whether the kernel has a route for exactly this prefix in table main.
fn kernel_has(prefix: &str) -> bool {
    let family = if prefix.contains(':') { "-6" } else { "-4" };
    !ip(&format!("{family} route show table main exact {prefix}"))
        .trim()
        .is_empty()
}

struct Fib {
    snapshot: Arc<RwLock<FibSnapshot>>,
    changes: watch::Receiver<()>,
    status: watch::Receiver<FibStatus>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fib {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fib {
    /// A snapshot of table main whose first resynchronization comes 1 ms after
    /// it is found to be needed, so that no test passes because of the delay.
    async fn start() -> Self {
        let backoff =
            ResyncBackoff::new(Duration::from_millis(1), Duration::from_millis(100)).unwrap();
        let (fib, changes) = KernelFib::builder(RT_TABLE_MAIN)
            .resync_backoff(backoff)
            .build();
        let (snapshot, status) = (fib.snapshot(), fib.status());
        let task = tokio::spawn(async move {
            let err = fib.spawn().await.expect_err("only returns on failure");
            panic!("KernelFib could not open a netlink socket: {err}");
        });
        let mut fib = Self {
            snapshot,
            changes,
            status,
            task,
        };
        fib.wait("ready", |s| s.health().is_ready()).await;
        fib
    }

    async fn wait(&mut self, what: &str, pred: impl FnMut(&FibStatus) -> bool) -> FibStatus {
        let waited = tokio::time::timeout(Duration::from_secs(20), self.status.wait_for(pred));
        let Ok(status) = waited.await else {
            panic!("timed out waiting for {what}");
        };
        *status.expect("status channel open")
    }

    /// Waits until the snapshot has a route for `prefix`, or has none.
    async fn until(&mut self, prefix: &str, present: bool) {
        let waited = tokio::time::timeout(Duration::from_secs(5), async {
            while self.has(prefix) != present {
                self.changes.changed().await.expect("change channel open");
            }
        });
        assert!(
            waited.await.is_ok(),
            "{prefix}: snapshot {}, kernel {}",
            self.has(prefix),
            kernel_has(prefix)
        );
        assert_eq!(kernel_has(prefix), present, "{prefix} in the kernel");
    }

    fn has(&self, prefix: &str) -> bool {
        let s = self.snapshot.read().unwrap();
        s.routes_v4().any(|r| r.slot.dst.to_string() == prefix)
            || s.routes_v6().any(|r| r.slot.dst.to_string() == prefix)
    }

    fn reaches(&self, v4: &str, v6: &str) -> (bool, bool) {
        let s = self.snapshot.read().unwrap();
        (
            s.is_v4_reachable(v4.parse::<Ipv4Addr>().unwrap()),
            s.is_v6_reachable(v6.parse::<Ipv6Addr>().unwrap()),
        )
    }
}

/// Both families, through a gateway and on the device; the link then comes
/// back, and with it only the connected routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn routes_through_a_link_leave_the_snapshot_when_it_goes_down() {
    let link = "ibgpflushdown";
    dummy(link, &["10.184.1.1/24", "fd84:1::1/64"]);
    ip("route add 198.51.100.0/24 via 10.184.1.2 proto static");
    ip(&format!(
        "route add 198.51.101.0/24 dev {link} proto static"
    ));
    ip("-6 route add 2001:db8:841::/48 via fd84:1::2 proto static");
    let mut fib = Fib::start().await;
    let hops = ("198.51.100.7", "2001:db8:841::7");
    assert_eq!(fib.reaches(hops.0, hops.1), (true, true));

    ip(&format!("link set {link} down"));
    for prefix in [
        "198.51.100.0/24",
        "198.51.101.0/24",
        "10.184.1.0/24",
        "2001:db8:841::/48",
    ] {
        fib.until(prefix, false).await;
    }
    assert_eq!(fib.reaches(hops.0, hops.1), (false, false));

    ip(&format!("link set {link} up"));
    fib.until("10.184.1.0/24", true).await;
    fib.wait("ready again", |s| s.health().is_ready()).await;
    assert!(fib.reaches("10.184.1.2", hops.1).0);
    assert_eq!(fib.reaches(hops.0, hops.1), (false, false));
    ip(&format!("link del {link}"));
}

/// `fib_inetaddr_event`: "Last address was deleted from this interface.
/// Disable IP." The link stays up, so no link message says so. Removing one of
/// two addresses flushes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn routes_through_a_link_leave_the_snapshot_with_its_last_address() {
    let link = "ibgpflushaddr";
    dummy(link, &["10.184.2.1/24", "10.184.3.1/24"]);
    ip("route add 198.51.102.0/24 via 10.184.2.2 proto static");
    let mut fib = Fib::start().await;

    ip(&format!("addr del 10.184.3.1/24 dev {link}"));
    fib.until("10.184.3.0/24", false).await;
    fib.wait("ready again", |s| s.health().is_ready()).await;
    assert!(fib.has("198.51.102.0/24") && kernel_has("198.51.102.0/24"));

    ip(&format!("addr del 10.184.2.1/24 dev {link}"));
    fib.until("198.51.102.0/24", false).await;
    ip(&format!("link del {link}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn routes_through_a_deleted_link_leave_the_snapshot() {
    let link = "ibgpflushdel";
    dummy(link, &["10.184.4.1/24"]);
    ip("route add 198.51.103.0/24 via 10.184.4.2 proto static");
    let mut fib = Fib::start().await;
    ip(&format!("link del {link}"));
    fib.until("198.51.103.0/24", false).await;
}

/// `__remove_nexthop_fib` marks the routes dead and `fib_flush` removes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn routes_through_a_deleted_nexthop_object_leave_the_snapshot() {
    let link = "ibgpflushnh";
    dummy(link, &["10.184.5.1/24"]);
    ip(&format!("nexthop add id 184 via 10.184.5.2 dev {link}"));
    ip("route add 198.51.104.0/24 nhid 184 proto static");
    let mut fib = Fib::start().await;
    assert!(fib.has("198.51.104.0/24"));
    ip("nexthop del id 184");
    fib.until("198.51.104.0/24", false).await;
    ip(&format!("link del {link}"));
}

/// The kernel announces a link going down before it flushes
/// (`netif_close_many` sends `RTM_NEWLINK`, then calls the notifier), so a dump
/// made at once can still list the routes. With this many routes the flush
/// takes far longer than the 1 ms this snapshot waits, and the first time it
/// calls itself ready again it must hold none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn a_dump_waits_for_a_flush_that_is_still_running() {
    use std::fmt::Write as _;
    let link = "ibgpflushbig";
    dummy(link, &["10.184.6.1/24"]);
    // The link's IPv6 routes would go too, with notifications, and one that
    // arrives during a dump makes the supervisor dump again whatever it holds.
    std::fs::write(format!("/proc/sys/net/ipv6/conf/{link}/disable_ipv6"), "1").unwrap();
    let mut commands = String::new();
    for i in 0..200_000_u32 {
        let dst = Ipv4Addr::from_bits(Ipv4Addr::new(100, 64, 0, 0).to_bits() + i);
        writeln!(commands, "route add {dst}/32 dev {link} proto static").unwrap();
    }
    ip_batch(&commands);
    let held = |snapshot: &RwLock<FibSnapshot>| {
        let s = snapshot.read().unwrap();
        s.routes_v4()
            .filter(|r| r.slot.dst.addr().octets()[0] == 100)
            .count()
    };
    let mut fib = Fib::start().await;
    assert_eq!(held(&fib.snapshot), 200_000);

    let down = tokio::task::spawn_blocking(move || ip(&format!("link set {link} down")));
    // Another test's flush can cause a dump before this one's.
    let snapshot = Arc::clone(&fib.snapshot);
    fib.wait("ready without some of the routes", |s| {
        s.health().is_ready() && held(&snapshot) < 200_000
    })
    .await;
    assert_eq!(held(&snapshot), 0, "a dump that a flush outlasted");
    down.await.unwrap();
    ip(&format!("link del {link}"));
}
