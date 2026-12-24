//! Live-kernel checks for the FIB snapshot:
//!
//! - issue #56: routes with the same prefix but different priorities are
//!   separate kernel routes, and the snapshot must keep both;
//! - issue #57: a negative route (blackhole, unreachable, prohibit, throw)
//!   beneath a covering unicast route makes the covered destinations
//!   unreachable. These tests compare the oracle with the kernel's own lookup
//!   (`RTM_GETROUTE` for one destination, which is what `ip route get` sends);
//! - issue #59: when the kernel drops notifications because the socket's
//!   receive buffer is full (`ENOBUFS`, netlink(7)), the snapshot reports the
//!   loss and resynchronizes until it agrees with a fresh dump;
//! - issue #185: a dump also lists what the kernel cached about one
//!   destination (a path MTU or a redirect), which is not a route.
//!
//! The tests run in parallel in one namespace, so each uses its own prefixes
//! and interfaces (prefixed `ironbgptest`), and none adds a real default route.
//!
//! These tests add and delete real routes, so they are `#[ignore]`d and must
//! run inside a **disposable network namespace** with `CAP_NET_ADMIN`:
//!
//! ```text
//! cargo test -p ironbgp-sys --test kernel_fib_netns --no-run
//! sudo unshare --net -- <test binary> --ignored
//! ```
//!
//! A Docker container has its own namespace, so
//! `docker run --cap-add NET_ADMIN --sysctl net.ipv6.conf.all.disable_ipv6=0 ...`
//! works too (use `--network none`). As a guard, each test refuses to run if
//! any interface other than `lo` and the ones these tests create is up. A
//! fresh namespace has only `lo` and the kernel's fallback tunnel devices
//! (`tunl0`, `sit0`, ...), which start down; a host namespace has up NICs.
//!
//! What the kernel does here is described in `net/ipv4/fib_trie.c`
//! (`fib_table_insert` keys aliases by "[prefix,dscp,priority]") and
//! `net/ipv6/ip6_fib.c` (`fib6_add_rt2node` keeps one route per metric for a
//! given next hop).

#![cfg(target_os = "linux")]

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU32,
    sync::{Arc, RwLock, atomic::Ordering},
    time::{Duration, Instant},
};

use futures::{StreamExt, TryStreamExt};
use ironbgp_sys::{
    FibSnapshot, FibWrite, FibWriter, KernelFib, OwnedRoute, RT_TABLE_MAIN, RouteLedger,
    fib::{
        CheckInterval, FibLookup, FibStatus, ImmediateNextHop, InterfaceIndex, KernelFibBuilder,
        NoNextHop, RejectKind, Resolution, ResyncBackoff,
    },
};
use netlink_packet_core::{
    NLM_F_ACK, NLM_F_APPEND, NLM_F_CREATE, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload,
};
use netlink_packet_route::{
    RouteNetlinkMessage,
    link::{LinkAttribute, LinkFlags},
    route::{
        RouteAddress, RouteAttribute, RouteFlags, RouteMessage, RoutePreference, RouteProtocol,
        RouteScope, RouteType, RouteVia,
    },
};
use rtnetlink::{Handle, LinkDummy, LinkUnspec, RouteMessageBuilder};

/// Every interface these tests create starts with this.
const OWN_LINK_PREFIX: &str = "ironbgptest";

fn connect() -> Handle {
    let (conn, handle, _) = rtnetlink::new_connection().expect("netlink socket");
    tokio::spawn(conn);
    handle
}

/// Panics if any interface other than `lo` and ours is administratively up.
async fn assert_disposable_namespace(handle: &Handle) {
    let links: Vec<_> = handle
        .link()
        .get()
        .execute()
        .try_collect()
        .await
        .expect("link dump");
    for link in links {
        let name = link
            .attributes
            .iter()
            .find_map(|a| match a {
                LinkAttribute::IfName(n) => Some(n.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let up = link.header.flags.contains(LinkFlags::Up);
        assert!(
            name == "lo" || name.starts_with(OWN_LINK_PREFIX) || !up,
            "refusing to modify routes: interface {name:?} is up, which suggests this \
             is not a disposable network namespace (run under `unshare --net`)"
        );
    }
}

/// Creates an up dummy interface and returns its index.
async fn dummy(handle: &Handle, name: &str) -> u32 {
    assert!(name.starts_with(OWN_LINK_PREFIX));
    assert_disposable_namespace(handle).await;
    handle
        .link()
        .add(LinkDummy::new(name).up().build())
        .execute()
        .await
        .expect("create dummy link (needs CAP_NET_ADMIN)");
    let link = handle
        .link()
        .get()
        .match_name(name.to_string())
        .execute()
        .try_next()
        .await
        .expect("link lookup")
        .expect("link exists");
    link.header.index
}

async fn add_v4(handle: &Handle, dst: Ipv4Addr, len: u8, oif: u32, metric: u32) {
    let msg = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(dst, len)
        .output_interface(oif)
        .scope(RouteScope::Link)
        .priority(metric)
        .build();
    handle
        .route()
        .add(msg)
        .execute()
        .await
        .expect("add IPv4 route");
}

async fn del_v4(handle: &Handle, dst: Ipv4Addr, len: u8, oif: u32, metric: u32) {
    let msg = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(dst, len)
        .output_interface(oif)
        .scope(RouteScope::Link)
        .priority(metric)
        .build();
    handle
        .route()
        .del(msg)
        .execute()
        .await
        .expect("delete IPv4 route");
}

async fn add_v6(handle: &Handle, dst: Ipv6Addr, len: u8, oif: u32, metric: u32) {
    let msg = RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix(dst, len)
        .output_interface(oif)
        .priority(metric)
        .build();
    handle
        .route()
        .add(msg)
        .execute()
        .await
        .expect("add IPv6 route");
}

async fn del_v6(handle: &Handle, dst: Ipv6Addr, len: u8, oif: u32, metric: u32) {
    let msg = RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix(dst, len)
        .output_interface(oif)
        .priority(metric)
        .build();
    handle
        .route()
        .del(msg)
        .execute()
        .await
        .expect("delete IPv6 route");
}

/// Waits until `probe` holds for the snapshot, or panics after 5 s.
async fn eventually(
    snap: &Arc<RwLock<FibSnapshot>>,
    what: &str,
    probe: impl Fn(&FibSnapshot) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if probe(&snap.read().unwrap()) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A `KernelFib` on the main table that retries a dump soon: the tests change
/// one table in parallel, which interrupts each other's dumps, and with the
/// default delays a few in a row outlast the wait for it to be ready.
fn main_table() -> KernelFibBuilder {
    let backoff = ResyncBackoff::new(Duration::from_millis(20), Duration::from_millis(500));
    KernelFib::builder(RT_TABLE_MAIN).resync_backoff(backoff.unwrap())
}

/// Starts a `KernelFib` on the main table and waits until it is ready.
async fn start_fib() -> (Arc<RwLock<FibSnapshot>>, tokio::task::JoinHandle<()>) {
    let (snap, _, task) = start_built_fib(main_table()).await;
    (snap, task)
}

/// Starts a configured `KernelFib` and waits until it is ready.
async fn start_built_fib(
    builder: KernelFibBuilder,
) -> (
    Arc<RwLock<FibSnapshot>>,
    tokio::sync::watch::Receiver<FibStatus>,
    tokio::task::JoinHandle<()>,
) {
    let (fib, mut changes) = builder.build();
    let snap = fib.snapshot();
    let mut status = fib.status();
    let task = tokio::spawn(async move {
        let err = fib.spawn().await.expect_err("only returns on failure");
        panic!("KernelFib could not open a netlink socket: {err}");
    });
    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("initial dump within 5 s")
        .expect("change channel open");
    wait_status(&mut status, "ready", |s| s.health().is_ready()).await;
    (snap, status, task)
}

/// Waits until `pred` holds for the status, or panics after 30 s.
async fn wait_status(
    status: &mut tokio::sync::watch::Receiver<FibStatus>,
    what: &str,
    pred: impl FnMut(&FibStatus) -> bool,
) -> FibStatus {
    let waited = tokio::time::timeout(Duration::from_secs(30), async {
        *status.wait_for(pred).await.expect("status channel open")
    })
    .await;
    waited.unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", *status.borrow()))
}

fn count_v4(s: &FibSnapshot, dst: Ipv4Addr) -> usize {
    s.routes_v4().filter(|r| r.slot.dst.addr() == dst).count()
}

fn count_v6(s: &FibSnapshot, dst: Ipv6Addr) -> usize {
    s.routes_v6().filter(|r| r.slot.dst.addr() == dst).count()
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv4_incremental_updates_keep_both_priorities() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56a").await;
    let (snap, task) = start_fib().await;
    let dst: Ipv4Addr = "198.51.100.0".parse().unwrap();
    let probe: Ipv4Addr = "198.51.100.7".parse().unwrap();
    let metric = |s: &FibSnapshot| s.igp_metric_v4(probe);

    for (first, second) in [(10, 100), (100, 10)] {
        add_v4(&handle, dst, 24, oif, first).await;
        add_v4(&handle, dst, 24, oif, second).await;
        eventually(&snap, "both routes present", |s| count_v4(s, dst) == 2).await;
        assert_eq!(
            metric(&snap.read().unwrap()),
            Some(10),
            "added {first} then {second}"
        );

        // Delete the backup: the primary must survive.
        del_v4(&handle, dst, 24, oif, 100).await;
        eventually(&snap, "backup removed", |s| count_v4(s, dst) == 1).await;
        assert_eq!(metric(&snap.read().unwrap()), Some(10));

        // Put it back, delete the primary: fall back to the backup.
        add_v4(&handle, dst, 24, oif, 100).await;
        eventually(&snap, "backup re-added", |s| count_v4(s, dst) == 2).await;
        del_v4(&handle, dst, 24, oif, 10).await;
        eventually(&snap, "primary removed", |s| count_v4(s, dst) == 1).await;
        assert_eq!(metric(&snap.read().unwrap()), Some(100));

        del_v4(&handle, dst, 24, oif, 100).await;
        eventually(&snap, "all removed", |s| count_v4(s, dst) == 0).await;
        assert_eq!(metric(&snap.read().unwrap()), None);
    }
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv6_incremental_updates_keep_both_priorities() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56b").await;
    let (snap, task) = start_fib().await;
    let dst: Ipv6Addr = "2001:db8:56::".parse().unwrap();
    let probe: Ipv6Addr = "2001:db8:56::7".parse().unwrap();
    let metric = |s: &FibSnapshot| s.igp_metric_v6(probe);

    for (first, second) in [(10, 100), (100, 10)] {
        add_v6(&handle, dst, 64, oif, first).await;
        add_v6(&handle, dst, 64, oif, second).await;
        eventually(&snap, "both routes present", |s| count_v6(s, dst) == 2).await;
        assert_eq!(
            metric(&snap.read().unwrap()),
            Some(10),
            "added {first} then {second}"
        );

        del_v6(&handle, dst, 64, oif, 100).await;
        eventually(&snap, "backup removed", |s| count_v6(s, dst) == 1).await;
        assert_eq!(metric(&snap.read().unwrap()), Some(10));

        add_v6(&handle, dst, 64, oif, 100).await;
        eventually(&snap, "backup re-added", |s| count_v6(s, dst) == 2).await;
        del_v6(&handle, dst, 64, oif, 10).await;
        eventually(&snap, "primary removed", |s| count_v6(s, dst) == 1).await;
        assert_eq!(metric(&snap.read().unwrap()), Some(100));

        del_v6(&handle, dst, 64, oif, 100).await;
        eventually(&snap, "all removed", |s| count_v6(s, dst) == 0).await;
        assert_eq!(metric(&snap.read().unwrap()), None);
    }
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn initial_dump_keeps_both_priorities() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56c").await;
    let dst4: Ipv4Addr = "203.0.113.0".parse().unwrap();
    let dst6: Ipv6Addr = "2001:db8:57::".parse().unwrap();
    // The kernel orders these by priority whatever the insertion order.
    add_v4(&handle, dst4, 24, oif, 100).await;
    add_v4(&handle, dst4, 24, oif, 10).await;
    add_v6(&handle, dst6, 64, oif, 100).await;
    add_v6(&handle, dst6, 64, oif, 10).await;

    let (snap, task) = start_fib().await;
    {
        let s = snap.read().unwrap();
        assert_eq!(count_v4(&s, dst4), 2);
        assert_eq!(count_v6(&s, dst6), 2);
        assert_eq!(s.igp_metric_v4("203.0.113.9".parse().unwrap()), Some(10));
        assert_eq!(s.igp_metric_v6("2001:db8:57::9".parse().unwrap()), Some(10));
    }

    // The dumped state and later events agree: deleting the primary leaves
    // the backup.
    del_v4(&handle, dst4, 24, oif, 10).await;
    del_v6(&handle, dst6, 64, oif, 10).await;
    eventually(&snap, "primaries removed", |s| {
        count_v4(s, dst4) == 1 && count_v6(s, dst6) == 1
    })
    .await;
    let s = snap.read().unwrap();
    assert_eq!(s.igp_metric_v4("203.0.113.9".parse().unwrap()), Some(100));
    assert_eq!(
        s.igp_metric_v6("2001:db8:57::9".parse().unwrap()),
        Some(100)
    );
    drop(s);
    task.abort();
}

// ── PR #122 review: untracked routes sharing a slot or ECMP set ──────────────

/// Sends `RTM_NEWROUTE` with exactly `flags` (rtnetlink's builder only offers
/// EXCL or REPLACE) and panics if the kernel rejects it.
async fn new_route_with_flags(handle: &Handle, route: RouteMessage, flags: u16) {
    let mut req = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(route));
    req.header.flags = NLM_F_REQUEST | NLM_F_ACK | flags;
    let mut responses = handle.clone().request(req).expect("send RTM_NEWROUTE");
    while let Some(msg) = responses.next().await {
        if let NetlinkPayload::Error(e) = msg.payload {
            assert!(e.code.is_none(), "kernel rejected RTM_NEWROUTE: {e:?}");
        }
    }
}

fn v6_via(dst: Ipv6Addr, gw: &str, oif: u32, protocol: RouteProtocol) -> RouteMessage {
    RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix(dst, 64)
        .gateway(gw.parse().unwrap())
        .output_interface(oif)
        .priority(10)
        .protocol(protocol)
        .build()
}

fn v4_route(dst: Ipv4Addr, gw: Option<&str>, oif: u32, protocol: RouteProtocol) -> RouteMessage {
    let mut b = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(dst, 24)
        .output_interface(oif)
        .priority(10)
        .protocol(protocol);
    b = match gw {
        Some(gw) => b.gateway(gw.parse().unwrap()),
        None => b.scope(RouteScope::Link),
    };
    b.build()
}

async fn del(handle: &Handle, route: RouteMessage) {
    handle
        .route()
        .del(route)
        .execute()
        .await
        .expect("delete route");
}

/// Adds a marker route and waits for it, so every earlier event has been
/// applied (the kernel delivers notifications in order).
async fn barrier_v4(handle: &Handle, snap: &Arc<RwLock<FibSnapshot>>, oif: u32, dst: Ipv4Addr) {
    add_v4(handle, dst, 24, oif, 1).await;
    eventually(snap, "marker route", |s| count_v4(s, dst) == 1).await;
}

async fn barrier_v6(handle: &Handle, snap: &Arc<RwLock<FibSnapshot>>, oif: u32, dst: Ipv6Addr) {
    add_v6(handle, dst, 64, oif, 1).await;
    eventually(snap, "marker route", |s| count_v6(s, dst) == 1).await;
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn mixed_protocol_ipv6_ecmp_leaves_nothing_after_both_deletes() {
    // A static and a BGP route appended into one ECMP set. rt6_fill_node
    // reports a set under one route's protocol, so the BGP leg must not be
    // taken for static by incremental events, and its delete must apply.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56d").await;
    let dump_dst: Ipv6Addr = "2001:db8:99::".parse().unwrap();
    let live_dst: Ipv6Addr = "2001:db8:9a::".parse().unwrap();
    let append = NLM_F_CREATE | NLM_F_APPEND;

    // Present before the initial dump.
    new_route_with_flags(
        &handle,
        v6_via(dump_dst, "fe80::1", oif, RouteProtocol::Static),
        append,
    )
    .await;
    new_route_with_flags(
        &handle,
        v6_via(dump_dst, "fe80::2", oif, RouteProtocol::Bgp),
        append,
    )
    .await;
    let (snap, task) = start_fib().await;
    // And added while running.
    new_route_with_flags(
        &handle,
        v6_via(live_dst, "fe80::1", oif, RouteProtocol::Static),
        append,
    )
    .await;
    new_route_with_flags(
        &handle,
        v6_via(live_dst, "fe80::2", oif, RouteProtocol::Bgp),
        append,
    )
    .await;
    barrier_v6(&handle, &snap, oif, "2001:db8:98::".parse().unwrap()).await;

    // fib6_dump_node dumps the set once, headed by the static route, so the
    // BGP leg's protocol is unknown after the dump and it counts as a path.
    // Single-route appends are each headed by the route they add, so the
    // incremental BGP leg is known and not counted.
    for (dst, probe, counted) in [
        (dump_dst, "2001:db8:99::1", 2),
        (live_dst, "2001:db8:9a::1", 1),
    ] {
        let probe: Ipv6Addr = probe.parse().unwrap();
        {
            let s = snap.read().unwrap();
            assert_eq!(count_v6(&s, dst), counted);
            assert_eq!(s.igp_metric_v6(probe), Some(10));
        }
        del(&handle, v6_via(dst, "fe80::1", oif, RouteProtocol::Static)).await;
        del(&handle, v6_via(dst, "fe80::2", oif, RouteProtocol::Bgp)).await;
    }
    barrier_v6(&handle, &snap, oif, "2001:db8:97::".parse().unwrap()).await;
    let s = snap.read().unwrap();
    assert_eq!(s.igp_metric_v6("2001:db8:99::1".parse().unwrap()), None);
    assert_eq!(s.igp_metric_v6("2001:db8:9a::1".parse().unwrap()), None);
    drop(s);
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn replacing_a_leading_bgp_alias_keeps_the_static_alias() {
    // Slot order [BGP, static] (BGP prepended with NLM_F_CREATE only). An
    // NLM_F_REPLACE of BGP replaces `fa_first`, the BGP alias.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56e").await;
    handle
        .address()
        .add(oif, "192.0.2.100".parse().unwrap(), 24)
        .execute()
        .await
        .expect("address for the BGP gateways");
    let dump_dst: Ipv4Addr = "198.18.1.0".parse().unwrap();
    let live_dst: Ipv4Addr = "198.18.3.0".parse().unwrap();

    let setup = |dst| {
        let handle = handle.clone();
        async move {
            add_static_then_prepend_bgp(&handle, dst, oif).await;
        }
    };
    setup(dump_dst).await;
    let (snap, task) = start_fib().await;
    setup(live_dst).await;
    barrier_v4(&handle, &snap, oif, "198.18.2.0".parse().unwrap()).await;

    for dst in [dump_dst, live_dst] {
        let replacement = v4_route(dst, Some("192.0.2.2"), oif, RouteProtocol::Bgp);
        handle
            .route()
            .add(replacement)
            .replace()
            .execute()
            .await
            .expect("replace the BGP alias");
    }
    barrier_v4(&handle, &snap, oif, "198.18.4.0".parse().unwrap()).await;

    // The kernel still has both aliases; the static one must still count.
    let s = snap.read().unwrap();
    assert_eq!(s.igp_metric_v4("198.18.1.7".parse().unwrap()), Some(10));
    assert_eq!(s.igp_metric_v4("198.18.3.7".parse().unwrap()), Some(10));
    drop(s);
    task.abort();
}

async fn add_static_then_prepend_bgp(handle: &Handle, dst: Ipv4Addr, oif: u32) {
    handle
        .route()
        .add(v4_route(dst, None, oif, RouteProtocol::Static))
        .execute()
        .await
        .expect("static alias");
    new_route_with_flags(
        handle,
        v4_route(dst, Some("192.0.2.1"), oif, RouteProtocol::Bgp),
        NLM_F_CREATE,
    )
    .await;
}

// ── PR #122 review round 2: dumps report an ECMP set once ────────────────────

/// Two metric-10 routes for `dst` via `fe80::1` then `fe80::2`, appended into one
/// ECMP set.
async fn ecmp_pair(handle: &Handle, dst: Ipv6Addr, oif: u32, protocols: [RouteProtocol; 2]) {
    for (gw, protocol) in ["fe80::1", "fe80::2"].into_iter().zip(protocols) {
        new_route_with_flags(
            handle,
            v6_via(dst, gw, oif, protocol),
            NLM_F_CREATE | NLM_F_APPEND,
        )
        .await;
    }
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn dumped_static_ecmp_set_keeps_the_surviving_sibling() {
    // fib6_dump_node dumps the set once and skips the second sibling, so its
    // protocol is never reported. It must still count once the first goes.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56f").await;
    let dst: Ipv6Addr = "2001:db8:200::".parse().unwrap();
    let probe: Ipv6Addr = "2001:db8:200::1".parse().unwrap();
    ecmp_pair(
        &handle,
        dst,
        oif,
        [RouteProtocol::Static, RouteProtocol::Static],
    )
    .await;

    let (snap, task) = start_fib().await;
    assert_eq!(snap.read().unwrap().igp_metric_v6(probe), Some(10));
    del(&handle, v6_via(dst, "fe80::1", oif, RouteProtocol::Static)).await;
    barrier_v6(&handle, &snap, oif, "2001:db8:201::".parse().unwrap()).await;
    assert_eq!(
        snap.read().unwrap().igp_metric_v6(probe),
        Some(10),
        "the static route via fe80::2 is still in the kernel"
    );
    del(&handle, v6_via(dst, "fe80::2", oif, RouteProtocol::Static)).await;
    barrier_v6(&handle, &snap, oif, "2001:db8:203::".parse().unwrap()).await;
    assert_eq!(snap.read().unwrap().igp_metric_v6(probe), None);
    task.abort();
}

/// The kernel's dump message for the IPv6 route set at `dst`, with the
/// destination removed so sets at different prefixes can be compared.
async fn dumped_set_without_destination(handle: &Handle, dst: Ipv6Addr) -> RouteMessage {
    let all: Vec<RouteMessage> = handle
        .route()
        .get(RouteMessageBuilder::<Ipv6Addr>::new().build())
        .execute()
        .try_collect()
        .await
        .expect("IPv6 route dump");
    let mut matching = all.into_iter().filter(|m| {
        m.attributes
            .iter()
            .any(|a| matches!(a, RouteAttribute::Destination(RouteAddress::Inet6(d)) if *d == dst))
    });
    let mut msg = matching.next().expect("set is dumped");
    assert!(matching.next().is_none(), "fib6_dump_node dumps a set once");
    msg.attributes
        .retain(|a| !matches!(a, RouteAttribute::Destination(_)));
    msg
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn bgp_first_mixed_set_dumps_identically_to_an_all_bgp_set() {
    // Review round 3: the inference policy is forced by the ABI. A BGP-first
    // static+BGP set and an all-BGP set produce the same dump message, so
    // the static sibling cannot be told apart and is inferred to be BGP.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56g").await;
    let mixed: Ipv6Addr = "2001:db8:202::".parse().unwrap();
    let all_bgp: Ipv6Addr = "2001:db8:206::".parse().unwrap();
    ecmp_pair(
        &handle,
        mixed,
        oif,
        [RouteProtocol::Bgp, RouteProtocol::Static],
    )
    .await;
    ecmp_pair(
        &handle,
        all_bgp,
        oif,
        [RouteProtocol::Bgp, RouteProtocol::Bgp],
    )
    .await;

    assert_eq!(
        dumped_set_without_destination(&handle, mixed).await,
        dumped_set_without_destination(&handle, all_bgp).await,
        "the kernel reports both sets with the same bytes"
    );

    let (snap, task) = start_fib().await;
    let s = snap.read().unwrap();
    assert_eq!(s.igp_metric_v6("2001:db8:206::1".parse().unwrap()), None);
    assert_eq!(
        s.igp_metric_v6("2001:db8:202::1".parse().unwrap()),
        None,
        "documented: the unreported static sibling is inferred to be BGP"
    );
    drop(s);
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn all_bgp_ecmp_set_is_not_igp_reachability_live_or_after_a_dump() {
    // Review round 3: an all-BGP ECMP set gives no IGP path, whether learned
    // from events or from a restart's dump.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56h").await;
    let dst: Ipv6Addr = "2001:db8:207::".parse().unwrap();
    let probe: Ipv6Addr = "2001:db8:207::1".parse().unwrap();
    let (live, live_task) = start_fib().await;
    ecmp_pair(&handle, dst, oif, [RouteProtocol::Bgp, RouteProtocol::Bgp]).await;
    barrier_v6(&handle, &live, oif, "2001:db8:208::".parse().unwrap()).await;
    assert_eq!(live.read().unwrap().igp_metric_v6(probe), None);

    let (dumped, dumped_task) = start_fib().await;
    assert_eq!(dumped.read().unwrap().igp_metric_v6(probe), None);
    live_task.abort();
    dumped_task.abort();
}

// ── Issue #57: negative routes, compared with the kernel's own lookup ────────

/// The negative route types, in `ip-route(8)` order.
const NEGATIVE_TYPES: [RouteType; 4] = [
    RouteType::BlackHole,
    RouteType::Unreachable,
    RouteType::Prohibit,
    RouteType::Throw,
];

/// What a lookup ends in: `Ok` for a forwarding route, `Err(errno)` otherwise.
type Verdict = Result<(), i32>;

/// The kernel's verdict for `dst`: an `RTM_GETROUTE` request for that one
/// destination (no `NLM_F_DUMP`), as `ip route get` sends it. The kernel runs
/// its full output lookup, policy rules included (`inet_rtm_getroute`,
/// `inet6_rtm_getroute`), and answers with the route or the lookup's error.
async fn kernel_verdict(handle: &Handle, dst: IpAddr) -> Verdict {
    let msg = match dst {
        IpAddr::V4(a) => RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(a, 32)
            .build(),
        IpAddr::V6(a) => RouteMessageBuilder::<Ipv6Addr>::new()
            .destination_prefix(a, 128)
            .build(),
    };
    match handle.route().get(msg).execute().try_next().await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => panic!("RTM_GETROUTE for {dst} returned nothing"),
        Err(rtnetlink::Error::NetlinkError(e)) => {
            Err(-e.code.expect("netlink error carries an errno").get())
        }
        Err(e) => panic!("RTM_GETROUTE for {dst}: {e}"),
    }
}

/// The verdict the snapshot predicts. The errors are the ones `ip-route(8)`
/// says local senders get, which are the `fib_props` / `fib6_prop` errors:
/// blackhole `EINVAL`, unreachable `EHOSTUNREACH`, prohibit `EACCES`. A throw
/// ends the table lookup with `-EAGAIN`, which the rule walk treats as "no
/// route here"; with no later table holding a route, `__fib_lookup` turns the
/// final `-ESRCH` into `-ENETUNREACH` (IPv6 returns `ip6_null_entry`, whose
/// error is also `-ENETUNREACH`), exactly as when there is no route at all.
fn oracle_verdict<R>(lookup: FibLookup<'_, R>) -> Verdict {
    match lookup {
        FibLookup::Forward(_) => Ok(()),
        FibLookup::Reject { kind, .. } => Err(match kind {
            RejectKind::Blackhole => libc::EINVAL,
            RejectKind::Unreachable => libc::EHOSTUNREACH,
            RejectKind::Prohibit => libc::EACCES,
        }),
        FibLookup::Throw(_) | FibLookup::NoRoute => Err(libc::ENETUNREACH),
    }
}

fn snapshot_verdict(s: &FibSnapshot, dst: IpAddr) -> Verdict {
    match dst {
        IpAddr::V4(a) => oracle_verdict(s.lookup_v4(a)),
        IpAddr::V6(a) => oracle_verdict(s.lookup_v6(a)),
    }
}

fn reachable(s: &FibSnapshot, dst: IpAddr) -> bool {
    match dst {
        IpAddr::V4(a) => s.is_v4_reachable(a),
        IpAddr::V6(a) => s.is_v6_reachable(a),
    }
}

/// Asserts that the snapshot and the kernel agree on every probe, and that
/// both give `expected`.
async fn assert_agrees(
    handle: &Handle,
    snap: &Arc<RwLock<FibSnapshot>>,
    probes: &[(IpAddr, Verdict)],
    context: &str,
) {
    for &(dst, expected) in probes {
        let kernel = kernel_verdict(handle, dst).await;
        let (oracle, is_reachable) = {
            let s = snap.read().unwrap();
            (snapshot_verdict(&s, dst), reachable(&s, dst))
        };
        assert_eq!(kernel, expected, "{context}: kernel verdict for {dst}");
        assert_eq!(oracle, kernel, "{context}: oracle vs kernel for {dst}");
        assert_eq!(
            is_reachable,
            kernel.is_ok(),
            "{context}: is_reachable for {dst}"
        );
    }
}

/// The expected errno for traffic covered by a negative route of `kind`.
fn rejected_with(kind: RouteType) -> Verdict {
    Err(match kind {
        RouteType::BlackHole => libc::EINVAL,
        RouteType::Unreachable => libc::EHOSTUNREACH,
        RouteType::Prohibit => libc::EACCES,
        RouteType::Throw => libc::ENETUNREACH,
        other => panic!("{other:?} is not a negative type"),
    })
}

/// A negative route message. No gateway or device: `fib_create_info` refuses
/// them for these types ("Gateway, device and multipath can not be specified
/// for this route type").
fn negative_msg(dst: IpAddr, len: u8, kind: RouteType, metric: u32) -> RouteMessage {
    match dst {
        IpAddr::V4(a) => RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(a, len)
            .kind(kind)
            .priority(metric)
            .build(),
        IpAddr::V6(a) => RouteMessageBuilder::<Ipv6Addr>::new()
            .destination_prefix(a, len)
            .kind(kind)
            .priority(metric)
            .build(),
    }
}

async fn add_negative(handle: &Handle, dst: IpAddr, len: u8, kind: RouteType, metric: u32) {
    handle
        .route()
        .add(negative_msg(dst, len, kind, metric))
        .execute()
        .await
        .unwrap_or_else(|e| panic!("add {kind:?} {dst}/{len}: {e}"));
}

/// `ip route replace <kind> ...`: `NLM_F_REPLACE`, so the kernel swaps the
/// slot's route in place and sends no `RTM_DELROUTE` for the old one.
async fn replace_with_negative(
    handle: &Handle,
    dst: IpAddr,
    len: u8,
    kind: RouteType,
    metric: u32,
) {
    handle
        .route()
        .add(negative_msg(dst, len, kind, metric))
        .replace()
        .execute()
        .await
        .unwrap_or_else(|e| panic!("replace with {kind:?} {dst}/{len}: {e}"));
}

async fn del_negative(handle: &Handle, dst: IpAddr, len: u8, kind: RouteType, metric: u32) {
    handle
        .route()
        .del(negative_msg(dst, len, kind, metric))
        .execute()
        .await
        .unwrap_or_else(|e| panic!("delete {kind:?} {dst}/{len}: {e}"));
}

/// Adds a unicast device route.
async fn add_unicast(handle: &Handle, dst: IpAddr, len: u8, oif: u32, metric: u32) {
    match dst {
        IpAddr::V4(a) => add_v4(handle, a, len, oif, metric).await,
        IpAddr::V6(a) => add_v6(handle, a, len, oif, metric).await,
    }
}

async fn del_unicast(handle: &Handle, dst: IpAddr, len: u8, oif: u32, metric: u32) {
    match dst {
        IpAddr::V4(a) => del_v4(handle, a, len, oif, metric).await,
        IpAddr::V6(a) => del_v6(handle, a, len, oif, metric).await,
    }
}

/// Number of snapshot routes for `dst` (any length, any type).
fn count(s: &FibSnapshot, dst: IpAddr) -> usize {
    match dst {
        IpAddr::V4(a) => count_v4(s, a),
        IpAddr::V6(a) => count_v6(s, a),
    }
}

/// One family's addresses for the negative-route lifecycle.
///
/// The tests in this file run in parallel in one namespace, so each uses its
/// own prefixes; only [`initial_dump_of_negative_routes_agrees_with_the_kernel`]
/// adds a real default route, and every covering route here is more specific
/// than it.
struct Plan {
    /// The covering unicast route.
    covering: IpAddr,
    covering_len: u8,
    covering_metric: u32,
    negative: IpAddr,
    negative_len: u8,
    /// Inside the negative prefix.
    covered: IpAddr,
    /// Outside the negative prefix, so only the default covers it.
    outside: IpAddr,
}

/// The issue #57 acceptance sequence for one family, against the kernel:
/// a covering unicast route; each negative type beneath it makes the covered
/// address unreachable; deleting it restores reachability; replacing a
/// unicast route for the same prefix with a negative one does the same.
async fn negative_lifecycle(handle: &Handle, oif: u32, plan: &Plan) {
    let Plan {
        covering,
        covering_len,
        covering_metric,
        negative,
        negative_len: len,
        covered,
        outside,
    } = *plan;
    add_unicast(handle, covering, covering_len, oif, covering_metric).await;
    let (snap, task) = start_fib().await;
    assert_agrees(
        handle,
        &snap,
        &[(covered, Ok(())), (outside, Ok(()))],
        "covering route only",
    )
    .await;

    for kind in NEGATIVE_TYPES {
        let metric = 50;
        add_negative(handle, negative, len, kind, metric).await;
        eventually(&snap, "negative route tracked", |s| count(s, negative) == 1).await;
        assert_agrees(
            handle,
            &snap,
            &[(covered, rejected_with(kind)), (outside, Ok(()))],
            &format!("{kind:?} beneath the covering route"),
        )
        .await;

        del_negative(handle, negative, len, kind, metric).await;
        eventually(&snap, "negative route removed", |s| count(s, negative) == 0).await;
        assert_agrees(
            handle,
            &snap,
            &[(covered, Ok(())), (outside, Ok(()))],
            &format!("{kind:?} deleted"),
        )
        .await;

        // A unicast route for the prefix, then `ip route replace <kind>`.
        add_unicast(handle, negative, len, oif, metric).await;
        eventually(&snap, "unicast route tracked", |s| count(s, negative) == 1).await;
        replace_with_negative(handle, negative, len, kind, metric).await;
        eventually(&snap, "replaced by the negative route", |s| {
            !reachable(s, covered)
        })
        .await;
        assert_eq!(
            count(&snap.read().unwrap(), negative),
            1,
            "{kind:?} replaced"
        );
        assert_agrees(
            handle,
            &snap,
            &[(covered, rejected_with(kind)), (outside, Ok(()))],
            &format!("unicast replaced by {kind:?}"),
        )
        .await;
        del_negative(handle, negative, len, kind, metric).await;
        eventually(&snap, "replacement removed", |s| count(s, negative) == 0).await;
    }

    del_unicast(handle, covering, covering_len, oif, covering_metric).await;
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv4_negative_routes_beneath_a_covering_route_agree_with_the_kernel() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest57a").await;
    let plan = Plan {
        covering: "100.64.0.0".parse().unwrap(),
        covering_len: 10,
        covering_metric: 0,
        negative: "100.64.57.0".parse().unwrap(),
        negative_len: 24,
        covered: "100.64.57.7".parse().unwrap(),
        outside: "100.65.0.7".parse().unwrap(),
    };
    negative_lifecycle(&handle, oif, &plan).await;
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv6_negative_routes_beneath_a_covering_route_agree_with_the_kernel() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest57b").await;
    let plan = Plan {
        covering: "fd57::".parse().unwrap(),
        covering_len: 16,
        covering_metric: 1024,
        negative: "fd57:1::".parse().unwrap(),
        negative_len: 48,
        covered: "fd57:1::7".parse().unwrap(),
        outside: "fd57:2::7".parse().unwrap(),
    };
    negative_lifecycle(&handle, oif, &plan).await;
}

/// The initial dump: negative routes already present when the snapshot is
/// built, in several arrangements, all checked against the kernel.
///
/// The covering routes are `172.16.0.0/15` and `fd58::/16` rather than a
/// default route, because the other tests in this file run in parallel in the
/// same namespace and expect their own probes to be uncovered once they
/// delete their routes.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn initial_dump_of_negative_routes_agrees_with_the_kernel() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest57c").await;
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    add_unicast(&handle, ip("172.16.0.0"), 15, oif, 0).await;
    add_unicast(&handle, ip("fd58::"), 16, oif, 1024).await;

    let mut probes = Vec::new();
    // One negative route per type beneath the covering route.
    for (i, kind) in NEGATIVE_TYPES.into_iter().enumerate() {
        add_negative(&handle, ip(&format!("172.16.{i}.0")), 24, kind, 0).await;
        add_negative(&handle, ip(&format!("fd58:{i}::")), 48, kind, 1024).await;
        probes.push((ip(&format!("172.16.{i}.1")), rejected_with(kind)));
        probes.push((ip(&format!("fd58:{i}::1")), rejected_with(kind)));
    }

    // Same prefix, negative at the lower metric: the negative route wins.
    add_unicast(&handle, ip("172.17.2.0"), 24, oif, 100).await;
    add_negative(&handle, ip("172.17.2.0"), 24, RouteType::BlackHole, 10).await;
    probes.push((ip("172.17.2.1"), rejected_with(RouteType::BlackHole)));
    add_unicast(&handle, ip("fd58:100::"), 48, oif, 100).await;
    add_negative(&handle, ip("fd58:100::"), 48, RouteType::Prohibit, 10).await;
    probes.push((ip("fd58:100::1"), rejected_with(RouteType::Prohibit)));

    // Same prefix, negative at the higher metric: the unicast route wins.
    add_unicast(&handle, ip("172.17.3.0"), 24, oif, 10).await;
    add_negative(&handle, ip("172.17.3.0"), 24, RouteType::Unreachable, 100).await;
    probes.push((ip("172.17.3.1"), Ok(())));
    add_unicast(&handle, ip("fd58:101::"), 48, oif, 10).await;
    add_negative(&handle, ip("fd58:101::"), 48, RouteType::Unreachable, 100).await;
    probes.push((ip("fd58:101::1"), Ok(())));

    // A longer unicast route inside a negative prefix still forwards.
    add_negative(&handle, ip("172.17.128.0"), 17, RouteType::Throw, 0).await;
    add_unicast(&handle, ip("172.17.129.0"), 24, oif, 0).await;
    probes.push((ip("172.17.129.1"), Ok(())));
    probes.push((ip("172.17.130.1"), rejected_with(RouteType::Throw)));
    add_negative(&handle, ip("fd58:200::"), 24, RouteType::Throw, 1024).await;
    add_unicast(&handle, ip("fd58:201::"), 32, oif, 1024).await;
    probes.push((ip("fd58:201::1"), Ok(())));
    probes.push((ip("fd58:202::1"), rejected_with(RouteType::Throw)));

    // Outside every negative route the covering route forwards.
    probes.push((ip("172.17.0.1"), Ok(())));
    probes.push((ip("fd58:ffff::1"), Ok(())));

    let (snap, task) = start_fib().await;
    assert_agrees(&handle, &snap, &probes, "initial dump").await;
    task.abort();
}

// ── PR #123 review: IPv6 route preference and link-local space ───────────────

/// `ip -6 route append`: `NLM_F_CREATE | NLM_F_APPEND` without `NLM_F_EXCL`,
/// which `fib6_add_rt2node` would answer with `-EEXIST` for a second route of
/// the same metric.
async fn append(handle: &Handle, msg: RouteMessage) {
    new_route_with_flags(handle, msg, NLM_F_CREATE | NLM_F_APPEND).await;
}

fn unicast_v6_msg(dst: Ipv6Addr, len: u8, oif: u32, metric: u32) -> RouteMessage {
    RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix(dst, len)
        .output_interface(oif)
        .priority(metric)
        .build()
}

fn with_pref(mut msg: RouteMessage, pref: RoutePreference) -> RouteMessage {
    msg.attributes.push(RouteAttribute::Preference(pref));
    msg
}

/// Within one metric group IPv6 ranks routes by router preference
/// (`rt6_score_route`: `m |= IPV6_DECODE_PREF(...) << 2`; `find_match` keeps a
/// strictly better score) before list order, for negative and unicast routes
/// alike. Negative routes are always medium: `ip6_route_info_create`
/// overwrites a reject route's `fib6_flags`, dropping `RTF_PREF`.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv6_route_preference_between_negative_and_unicast_agrees_with_the_kernel() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest57d").await;
    let (snap, task) = start_fib().await;
    let ip6 = |s: &str| s.parse::<Ipv6Addr>().unwrap();
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();

    // Blackhole first, then a high-preference device route: the device route
    // wins although it comes second (Codex's reproduction).
    add_negative(&handle, ip("fd59::"), 64, RouteType::BlackHole, 100).await;
    append(
        &handle,
        with_pref(
            unicast_v6_msg(ip6("fd59::"), 64, oif, 100),
            RoutePreference::High,
        ),
    )
    .await;
    // A low-preference device route first, then a prohibit route: the
    // prohibit route wins, being medium.
    append(
        &handle,
        with_pref(
            unicast_v6_msg(ip6("fd59:1::"), 64, oif, 100),
            RoutePreference::Low,
        ),
    )
    .await;
    append(
        &handle,
        negative_msg(ip("fd59:1::"), 64, RouteType::Prohibit, 100),
    )
    .await;
    // An RTA_PREF on a negative route is dropped (ip6_route_info_create
    // overwrites its fib6_flags): a "low" unreachable route ahead of a medium
    // device route still wins by list order ...
    append(
        &handle,
        with_pref(
            negative_msg(ip("fd59:2::"), 64, RouteType::Unreachable, 100),
            RoutePreference::Low,
        ),
    )
    .await;
    append(&handle, unicast_v6_msg(ip6("fd59:2::"), 64, oif, 100)).await;
    // ... and a "high" blackhole behind a device route still loses by it.
    add_unicast(&handle, ip("fd59:3::"), 64, oif, 100).await;
    append(
        &handle,
        with_pref(
            negative_msg(ip("fd59:3::"), 64, RouteType::BlackHole, 100),
            RoutePreference::High,
        ),
    )
    .await;

    let probes = [
        (ip("fd59::1"), Ok(())),
        (ip("fd59:1::1"), rejected_with(RouteType::Prohibit)),
        (ip("fd59:2::1"), rejected_with(RouteType::Unreachable)),
        (ip("fd59:3::1"), Ok(())),
    ];
    eventually(&snap, "all eight routes tracked", |s| {
        ["fd59::", "fd59:1::", "fd59:2::", "fd59:3::"]
            .iter()
            .all(|p| count_v6(s, ip6(p)) == 2)
    })
    .await;
    assert_agrees(&handle, &snap, &probes, "incremental").await;
    task.abort();

    // The initial dump carries RTA_PREF too.
    let (dumped, task) = start_fib().await;
    assert_agrees(&handle, &dumped, &probes, "initial dump").await;
    task.abort();
}

/// The link-local fallback in `is_v6_reachable` applies only when no route
/// covers the address: a negative route over link-local space is honoured,
/// as the kernel honours it.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn negative_route_over_link_local_space_agrees_with_the_kernel() {
    let handle = connect();
    let _oif = dummy(&handle, "ironbgptest57e").await;
    let (snap, task) = start_fib().await;
    let net: IpAddr = "fe80:57::".parse().unwrap();
    let probe: IpAddr = "fe80:57::1".parse().unwrap();
    for kind in NEGATIVE_TYPES {
        add_negative(&handle, net, 64, kind, 100).await;
        eventually(&snap, "negative route tracked", |s| count(s, net) == 1).await;
        assert_agrees(
            &handle,
            &snap,
            &[(probe, rejected_with(kind))],
            &format!("{kind:?} over link-local space"),
        )
        .await;

        del_negative(&handle, net, 64, kind, 100).await;
        eventually(&snap, "negative route removed", |s| count(s, net) == 0).await;
        // With no route at all the oracle falls back to "on-link"; the kernel
        // has no route without an output interface. This is the documented
        // fallback, not a kernel comparison.
        assert!(reachable(&snap.read().unwrap(), probe), "{kind:?} removed");
    }
    task.abort();
}

// ── Re-reading a set after a delete ──────────────────────────────────────────

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn bgp_first_mixed_set_returns_the_static_path_once_the_bgp_route_goes() {
    // The dump describes the set through its BGP route, so the static route
    // is inferred to be BGP. Once the BGP route is deleted the kernel
    // describes the static route on its own, and a re-read must find it.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56i").await;
    let dst: Ipv6Addr = "2001:db8:220::".parse().unwrap();
    let probe: Ipv6Addr = "2001:db8:220::1".parse().unwrap();
    ecmp_pair(
        &handle,
        dst,
        oif,
        [RouteProtocol::Bgp, RouteProtocol::Static],
    )
    .await;

    let (snap, task) = start_fib().await;
    assert_eq!(
        snap.read().unwrap().igp_metric_v6(probe),
        None,
        "inferred from the dump"
    );
    del(&handle, v6_via(dst, "fe80::1", oif, RouteProtocol::Bgp)).await;
    // The re-read runs after the delete event, and a marker route's event can
    // be applied before it ends, so wait for the result itself.
    eventually(
        &snap,
        "the static route via fe80::2, the kernel's only route for the prefix",
        |s| s.igp_metric_v6(probe) == Some(10),
    )
    .await;
    del(&handle, v6_via(dst, "fe80::2", oif, RouteProtocol::Static)).await;
    eventually(&snap, "no route for the prefix", |s| count_v6(s, dst) == 0).await;
    assert_eq!(snap.read().unwrap().igp_metric_v6(probe), None);
    task.abort();
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn static_first_mixed_set_stops_counting_the_bgp_route_once_the_static_route_goes() {
    // The mirror image: the BGP route is inferred to be static and counts
    // until a re-read after the static route's delete describes it as BGP.
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest56j").await;
    let dst: Ipv6Addr = "2001:db8:223::".parse().unwrap();
    let probe: Ipv6Addr = "2001:db8:223::1".parse().unwrap();
    ecmp_pair(
        &handle,
        dst,
        oif,
        [RouteProtocol::Static, RouteProtocol::Bgp],
    )
    .await;

    let (snap, task) = start_fib().await;
    assert_eq!(count_v6(&snap.read().unwrap(), dst), 2, "inferred static");
    del(&handle, v6_via(dst, "fe80::1", oif, RouteProtocol::Static)).await;
    // Until the re-read ends, the BGP route still counts as static.
    eventually(
        &snap,
        "only the BGP route via fe80::2, which does not count",
        |s| s.igp_metric_v6(probe).is_none() && count_v6(s, dst) == 0,
    )
    .await;
    del(&handle, v6_via(dst, "fe80::2", oif, RouteProtocol::Bgp)).await;
    task.abort();
}

// ── Issue #59: recovery after notification loss ──────────────────────────────

/// The snapshot's routes inside `10.59.0.0/16`, the prefix the loss test uses
/// (no other test in this file touches it), sorted: the mirror is a hash map,
/// so two snapshots may list the same slots in different orders.
fn routes_in_10_59(s: &FibSnapshot) -> Vec<ironbgp_sys::fib::KernelRouteV4> {
    let mut routes: Vec<_> = s
        .routes_v4()
        .filter(|r| {
            let o = r.slot.dst.addr().octets();
            o[0] == 10 && o[1] == 59
        })
        .cloned()
        .collect();
    routes.sort_by_key(|r| (r.slot.dst.addr(), r.slot.dst.prefix_len(), r.slot.priority));
    routes
}

/// netlink(7): "The kernel can't send a netlink message if the socket buffer
/// is full: the message will be dropped [...] It is up to the application to
/// detect when this happens (via the `ENOBUFS` error returned by recvmsg(2))
/// and resynchronize."
///
/// The test's runtime is single-threaded, so while it blocks on another
/// thread that adds 1000 routes, the `KernelFib` connection task cannot read
/// its socket. A 1000-route burst does not fit in the (deliberately small)
/// receive buffer, so the kernel drops notifications and reports `ENOBUFS`
/// once the reader comes back. The snapshot must count the loss, recover
/// without help, and then hold exactly what a fresh dump holds.
#[tokio::test(flavor = "current_thread")]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn notifications_lost_to_enobufs_are_recovered_by_a_resync() {
    const ROUTES: u16 = 1000;
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest59a").await;
    let backoff =
        ResyncBackoff::new(Duration::from_millis(20), Duration::from_millis(500)).unwrap();
    let (snap, mut status, task) = start_built_fib(
        KernelFib::builder(RT_TABLE_MAIN)
            .resync_backoff(backoff)
            .receive_buffer(NonZeroU32::new(32 * 1024).unwrap()),
    )
    .await;
    let before = *status.borrow();
    assert_eq!(routes_in_10_59(&snap.read().unwrap()), []);

    // Block this runtime (and so the connection task) while routes are added.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let writer = connect();
            for i in 0..ROUTES {
                let [hi, lo] = i.to_be_bytes();
                add_v4(&writer, Ipv4Addr::new(10, 59, hi, lo), 32, oif, 0).await;
            }
        });
    })
    .join()
    .expect("route writer thread");

    // `losses` counts overruns and connection losses; the connection
    // stays up here, so this is the ENOBUFS.
    wait_status(&mut status, "the loss to be detected", |s| {
        s.losses() > before.losses()
    })
    .await;
    let ready = wait_status(&mut status, "recovery", |s| {
        s.health().is_ready() && s.resyncs() > before.resyncs()
    })
    .await;
    assert!(ready.resyncs() > before.resyncs(), "recovered by a redump");

    // Agreement with a fresh dump, which never saw the loss.
    let recovered = routes_in_10_59(&snap.read().unwrap());
    assert_eq!(recovered.len(), usize::from(ROUTES), "every route is known");
    let (fresh, _, fresh_task) = start_built_fib(KernelFib::builder(RT_TABLE_MAIN)).await;
    assert_eq!(recovered, routes_in_10_59(&fresh.read().unwrap()));
    fresh_task.abort();
    task.abort();
}

/// A snapshot that lacks routes the kernel has, with nothing lost, is found and
/// repaired by the periodic check (issue #187), against the real dump of a
/// table that holds every kind of route these tests make.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn a_silent_divergence_from_the_kernel_is_repaired() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest187").await;
    let interval = CheckInterval::new(Duration::from_millis(50)).unwrap();
    let (snap, mut status, task) = start_built_fib(main_table().check_interval(interval)).await;
    let (v4, v6): (Ipv4Addr, Ipv6Addr) = (
        "10.187.0.0".parse().unwrap(),
        "2001:db8:187::".parse().unwrap(),
    );
    let before = snap.read().unwrap().clone();
    add_v4(&handle, v4, 24, oif, 10).await;
    // Two gateways: an ECMP set, which one dump message describes.
    ecmp_pair(&handle, v6, oif, [RouteProtocol::Static; 2]).await;
    let known = |s: &FibSnapshot| (count_v4(s, v4), count_v6(s, v6)) == (1, 2);
    eventually(&snap, "both known", known).await;

    // As if neither had been notified. The other tests' links go down
    // meanwhile, and the dump that follows one repairs the snapshot as well:
    // then there was nothing for a check to find.
    let found = status.borrow().checks().diverged;
    for _ in 0..50 {
        snap.write().unwrap().clone_from(&before);
        eventually(&snap, "both known again", known).await;
        if status.borrow().checks().diverged > found {
            break;
        }
    }
    let checks = status.borrow().checks();
    assert!(
        checks.diverged > found,
        "never found by a check: {checks:?}"
    );
    wait_status(&mut status, "recovery", |s| s.health().is_ready()).await;
    assert!(known(&snap.read().unwrap()));
    task.abort();
}

// ── Issue #266: FibWriter writes states, whatever route is there ────────────
//
// ironbgpd's FIB writer keeps only the last operation per prefix, so each
// operation has to give the same result whatever BGP route the kernel holds.
// For IPv4, `fib_table_delete` matches the route type a delete names
// (`!cfg->fc_type || fa->fa_type == cfg->fc_type`).

/// `(protocol, type)` of every route in the main table for exactly this prefix.
async fn routes_for(handle: &Handle, dst: IpAddr, len: u8) -> Vec<(RouteProtocol, RouteType)> {
    let request = match dst {
        IpAddr::V4(_) => RouteMessageBuilder::<Ipv4Addr>::new().build(),
        IpAddr::V6(_) => RouteMessageBuilder::<Ipv6Addr>::new().build(),
    };
    let routes: Vec<RouteMessage> = handle
        .route()
        .get(request)
        .execute()
        .try_collect()
        .await
        .expect("route dump");
    routes
        .into_iter()
        .filter(|r| {
            r.header.destination_prefix_length == len
                && r.attributes.iter().any(|a| match a {
                    RouteAttribute::Destination(RouteAddress::Inet(v4)) => IpAddr::V4(*v4) == dst,
                    RouteAttribute::Destination(RouteAddress::Inet6(v6)) => IpAddr::V6(*v6) == dst,
                    _ => false,
                })
        })
        .map(|r| (r.header.protocol, r.header.kind))
        .collect()
}

/// A writer, and an interface with the gateways its unicast routes use.
async fn writer_with_gateway(handle: &Handle, link: &str, v4: Ipv4Addr, v6: Ipv6Addr) -> FibWriter {
    let index = dummy(handle, link).await;
    handle
        .address()
        .add(index, IpAddr::V4(v4), 24)
        .execute()
        .await
        .expect("add IPv4 address");
    handle
        .address()
        .add(index, IpAddr::V6(v6), 64)
        .execute()
        .await
        .expect("add IPv6 address");
    FibWriter::new(RT_TABLE_MAIN, 20).expect("netlink socket")
}

const BGP_UNICAST: (RouteProtocol, RouteType) = (RouteProtocol::Bgp, RouteType::Unicast);
const BGP_BLACKHOLE: (RouteProtocol, RouteType) = (RouteProtocol::Bgp, RouteType::BlackHole);

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv4_writes_do_not_depend_on_the_route_type_present() {
    let handle = connect();
    let writer = writer_with_gateway(
        &handle,
        "ironbgptest266a",
        "10.66.1.1".parse().unwrap(),
        "fd66:1::1".parse().unwrap(),
    )
    .await;
    let dst: Ipv4Addr = "198.19.66.0".parse().unwrap();
    let gw: Ipv4Addr = "10.66.1.2".parse().unwrap();
    let held = || routes_for(&handle, IpAddr::V4(dst), 24);

    // Each install replaces a route of the other type, leaving one route.
    writer
        .install_v4(dst, 24, ImmediateNextHop::direct(gw.into()))
        .await
        .unwrap();
    assert_eq!(held().await, [BGP_UNICAST]);
    writer.install_blackhole_v4(dst, 24).await.unwrap();
    assert_eq!(held().await, [BGP_BLACKHOLE]);
    writer
        .install_v4(dst, 24, ImmediateNextHop::direct(gw.into()))
        .await
        .unwrap();
    assert_eq!(held().await, [BGP_UNICAST]);

    // Each withdrawal removes the BGP route of either type.
    writer.withdraw_blackhole_v4(dst, 24).await.unwrap();
    assert_eq!(held().await, [], "withdraw_blackhole over unicast");
    writer.install_blackhole_v4(dst, 24).await.unwrap();
    writer.withdraw_v4(dst, 24).await.unwrap();
    assert_eq!(held().await, [], "withdraw over a null route");

    // Neither touches a route that is not BGP's.
    add_v4_static(&handle, dst, 24).await;
    writer.withdraw_v4(dst, 24).await.unwrap();
    writer.withdraw_blackhole_v4(dst, 24).await.unwrap();
    assert_eq!(
        held().await,
        [(RouteProtocol::Static, RouteType::BlackHole)]
    );
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn ipv6_writes_do_not_depend_on_the_route_type_present() {
    let handle = connect();
    let writer = writer_with_gateway(
        &handle,
        "ironbgptest266b",
        "10.66.2.1".parse().unwrap(),
        "fd66:2::1".parse().unwrap(),
    )
    .await;
    let dst: Ipv6Addr = "2001:db8:266::".parse().unwrap();
    let gw: Ipv6Addr = "fd66:2::2".parse().unwrap();
    let held = || routes_for(&handle, IpAddr::V6(dst), 48);

    writer
        .install_v6(dst, 48, ImmediateNextHop::direct(gw.into()))
        .await
        .unwrap();
    assert_eq!(held().await, [BGP_UNICAST]);
    writer.install_blackhole_v6(dst, 48).await.unwrap();
    assert_eq!(held().await, [BGP_BLACKHOLE]);
    writer
        .install_v6(dst, 48, ImmediateNextHop::direct(gw.into()))
        .await
        .unwrap();
    assert_eq!(held().await, [BGP_UNICAST]);

    writer.withdraw_blackhole_v6(dst, 48).await.unwrap();
    assert_eq!(held().await, [], "withdraw_blackhole over unicast");
    writer.install_blackhole_v6(dst, 48).await.unwrap();
    writer.withdraw_v6(dst, 48).await.unwrap();
    assert_eq!(held().await, [], "withdraw over a null route");

    add_v6_static(&handle, dst, 48).await;
    writer.withdraw_v6(dst, 48).await.unwrap();
    writer.withdraw_blackhole_v6(dst, 48).await.unwrap();
    assert_eq!(
        held().await,
        [(RouteProtocol::Static, RouteType::BlackHole)]
    );
}

/// A static null route at the writer's metric.
async fn add_v4_static(handle: &Handle, dst: Ipv4Addr, len: u8) {
    let mut msg = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(dst, len)
        .priority(20)
        .build();
    msg.header.kind = RouteType::BlackHole;
    handle
        .route()
        .add(msg)
        .execute()
        .await
        .expect("add static route");
}

async fn add_v6_static(handle: &Handle, dst: Ipv6Addr, len: u8) {
    let mut msg = RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix(dst, len)
        .priority(20)
        .build();
    msg.header.kind = RouteType::BlackHole;
    handle
        .route()
        .add(msg)
        .execute()
        .await
        .expect("add static route");
}

/// Issue #61: a later writer removes exactly what an earlier one recorded as
/// its own, at the table and metric it used, null routes included, and leaves
/// another instance's routes alone.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn routes_an_earlier_writer_recorded_are_removed_exactly() {
    let handle = connect();
    let record = Arc::new(Record::default());
    let earlier = writer_with_gateway(
        &handle,
        "ironbgptest61a",
        "10.66.61.1".parse().unwrap(),
        "fd66:61::1".parse().unwrap(),
    )
    .await
    .with_ledger(Arc::clone(&record) as Arc<dyn RouteLedger>);
    // Another instance, sharing the table at another metric.
    let other = FibWriter::new(RT_TABLE_MAIN, 30).expect("netlink socket");
    let dst4: Ipv4Addr = "198.19.61.0".parse().unwrap();
    let null4: Ipv4Addr = "198.19.62.0".parse().unwrap();
    let null6: Ipv6Addr = "2001:db8:61::".parse().unwrap();
    let hop = |a: &str| ImmediateNextHop::direct(a.parse().unwrap());
    earlier
        .install_v4(dst4, 24, hop("10.66.61.2"))
        .await
        .unwrap();
    earlier.install_blackhole_v4(null4, 24).await.unwrap();
    earlier.install_blackhole_v6(null6, 48).await.unwrap();
    other.install_v4(dst4, 24, hop("10.66.61.3")).await.unwrap();

    // The later writer has another metric configured; the record has the one
    // used.
    let later = FibWriter::new(RT_TABLE_MAIN, 99).expect("netlink socket");
    let left: Vec<OwnedRoute> = record.held.lock().unwrap().iter().copied().collect();
    assert_eq!(left.len(), 3);
    for route in &left {
        assert!(later.remove_left_behind(route).await.unwrap(), "{route:?}");
        assert!(!later.remove_left_behind(route).await.unwrap(), "once");
    }

    assert_eq!(
        holders(&handle, IpAddr::V4(dst4), 24).await,
        [(RouteProtocol::Bgp, Some("10.66.61.3".parse().unwrap()))]
    );
    assert_eq!(holders(&handle, IpAddr::V4(null4), 24).await, []);
    assert_eq!(holders(&handle, IpAddr::V6(null6), 48).await, []);
}

/// What a [`RouteLedger`] has on record as possibly held, and a point at which
/// to stop the process: a panic in the writing task.
#[derive(Default)]
struct Record {
    held: std::sync::Mutex<HashSet<OwnedRoute>>,
    /// Stop after recording a change, before the kernel is asked.
    die_after_recording: std::sync::atomic::AtomicBool,
    /// Stop after the kernel has removed, before that is noted.
    die_before_noting: std::sync::atomic::AtomicBool,
    broken: std::sync::atomic::AtomicBool,
}

impl RouteLedger for Record {
    fn record(&self, adding: &[OwnedRoute], _removing: &[OwnedRoute]) -> std::io::Result<()> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        self.held.lock().unwrap().extend(adding);
        assert!(
            !self.die_after_recording.load(Ordering::Relaxed),
            "stopped between the record and the kernel"
        );
        Ok(())
    }
    fn removed(&self, route: &OwnedRoute) {
        assert!(
            !self.die_before_noting.load(Ordering::Relaxed),
            "stopped between the kernel and the record"
        );
        self.held.lock().unwrap().remove(route);
    }
    fn failure(&self) -> Option<String> {
        None
    }
    fn recover(&self, _held: &[OwnedRoute]) -> std::io::Result<()> {
        Ok(())
    }
}

/// The next process: removes everything on record.
async fn clean_up_after(record: &Record) {
    let next = FibWriter::new(RT_TABLE_MAIN, 20).expect("netlink socket");
    let left: Vec<OwnedRoute> = record.held.lock().unwrap().iter().copied().collect();
    for route in &left {
        next.remove_left_behind(route).await.unwrap();
    }
}

/// A process stopped between recording a change and making it, or between
/// removing a route and noting that, leaves nothing the next one cannot remove,
/// and the next one touches nothing else.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn a_stop_between_the_record_and_the_kernel_leaves_nothing_behind() {
    let handle = connect();
    drop(
        writer_with_gateway(
            &handle,
            "ironbgptestownD",
            "10.67.43.1".parse().unwrap(),
            "fd67:43::1".parse().unwrap(),
        )
        .await,
    );
    for (dst, len, theirs, hops) in [
        (
            "198.19.43.0",
            24,
            "198.19.44.0",
            ["10.67.43.2", "10.67.43.3", "10.67.43.9"],
        ),
        (
            "2001:db8:6743::",
            48,
            "2001:db8:6744::",
            ["fd67:43::2", "fd67:43::3", "fd67:43::9"],
        ),
    ] {
        let dst: IpAddr = dst.parse().unwrap();
        let theirs: IpAddr = theirs.parse().unwrap();
        let [first, second, stranger] = hops.map(|a| a.parse::<IpAddr>().unwrap());
        add_other(&handle, theirs, len, stranger, RouteProtocol::Static).await;

        // (the writes already made, then the one the process dies in)
        let cases: [(Option<IpAddr>, Option<IpAddr>); 3] = [
            (None, Some(first)),         // dies before the first add
            (Some(first), Some(second)), // dies before a change
            (Some(first), None),         // dies after a removal
        ];
        for (before, during) in cases {
            let record = Arc::new(Record::default());
            let writer = Arc::new(
                FibWriter::new(RT_TABLE_MAIN, 20)
                    .expect("netlink socket")
                    .with_ledger(Arc::clone(&record) as Arc<dyn RouteLedger>),
            );
            if before.is_some() {
                set(&writer, dst, len, before).await;
            }
            match during {
                Some(_) => record.die_after_recording.store(true, Ordering::Relaxed),
                None => record.die_before_noting.store(true, Ordering::Relaxed),
            }
            let dying = Arc::clone(&writer);
            let died = tokio::spawn(async move {
                match during {
                    Some(_) => set(&dying, dst, len, during).await,
                    None => withdraw(&dying, dst, len).await,
                }
            })
            .await;
            assert!(died.is_err(), "{before:?} then {during:?}");

            record.die_after_recording.store(false, Ordering::Relaxed);
            record.die_before_noting.store(false, Ordering::Relaxed);
            clean_up_after(&record).await;
            assert_eq!(
                holders(&handle, dst, len).await,
                [],
                "{before:?} then {during:?}"
            );
            assert_eq!(
                holders(&handle, theirs, len).await,
                [(RouteProtocol::Static, Some(stranger))]
            );
        }

        // While nothing can be recorded, the kernel is left as it is.
        let record = Arc::new(Record::default());
        let writer = FibWriter::new(RT_TABLE_MAIN, 20)
            .expect("netlink socket")
            .with_ledger(Arc::clone(&record) as Arc<dyn RouteLedger>);
        set(&writer, dst, len, Some(first)).await;
        record.broken.store(true, Ordering::Relaxed);
        for to in [Some(second), None] {
            set(&writer, dst, len, to).await;
            assert_eq!(
                holders(&handle, dst, len).await,
                [(RouteProtocol::Bgp, Some(first))]
            );
        }
        let refused = match dst {
            IpAddr::V4(dst) => writer.withdraw_v4(dst, len).await,
            IpAddr::V6(dst) => writer.withdraw_v6(dst, len).await,
        };
        assert!(ironbgp_sys::fib::is_unrecorded(&refused.unwrap_err()));
        record.broken.store(false, Ordering::Relaxed);
        withdraw(&writer, dst, len).await;
        assert_eq!(holders(&handle, dst, len).await, []);
        remove_other(&handle, theirs, len, stranger, RouteProtocol::Static).await;
    }
}

/// The writer's own route moves between next hops and a null route, always
/// leaving exactly one route; an IPv6 update passes through an ECMP set.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn the_writers_own_route_is_changed_in_place() {
    let handle = connect();
    let writer = writer_with_gateway(
        &handle,
        "ironbgptestownC",
        "10.67.42.1".parse().unwrap(),
        "fd67:42::1".parse().unwrap(),
    )
    .await;
    for (dst, len, hops) in [
        ("198.19.42.0", 24, ["10.67.42.2", "10.67.42.3"]),
        ("2001:db8:6742::", 48, ["fd67:42::2", "fd67:42::3"]),
    ] {
        let dst: IpAddr = dst.parse().unwrap();
        let [first, second] = hops.map(|a| a.parse::<IpAddr>().unwrap());
        for to in [
            Some(first),
            Some(second),
            Some(second),
            None,
            None,
            Some(first),
        ] {
            set(&writer, dst, len, to).await;
            assert_eq!(
                holders(&handle, dst, len).await,
                [(RouteProtocol::Bgp, to)],
                "{dst} to {to:?}"
            );
        }
        withdraw(&writer, dst, len).await;
        assert_eq!(holders(&handle, dst, len).await, []);
    }
}

// ── Issue #299: the immediate next hop (RFC 4271 §5.1.3) ────────────────────
//
// The resolving route is read from the main table; the route that uses it is
// installed into another one, as with `next_hop_table` apart from `fib_table`.

const INSTALL_TABLE: u32 = 4299;

/// `(gateway, interface)` of the BGP route for exactly this prefix in
/// [`INSTALL_TABLE`].
async fn installed_via(
    handle: &Handle,
    dst: IpAddr,
    len: u8,
) -> Option<(Option<IpAddr>, Option<u32>)> {
    let request = match dst {
        IpAddr::V4(_) => RouteMessageBuilder::<Ipv4Addr>::new().build(),
        IpAddr::V6(_) => RouteMessageBuilder::<Ipv6Addr>::new().build(),
    };
    let routes: Vec<RouteMessage> = handle
        .route()
        .get(request)
        .execute()
        .try_collect()
        .await
        .expect("route dump");
    let address = |a: &RouteAddress| match a {
        RouteAddress::Inet(v4) => Some(IpAddr::V4(*v4)),
        RouteAddress::Inet6(v6) => Some(IpAddr::V6(*v6)),
        _ => None,
    };
    let found = routes.into_iter().find(|r| {
        r.header.protocol == RouteProtocol::Bgp
            && r.header.destination_prefix_length == len
            && r.attributes
                .iter()
                .any(|a| matches!(a, RouteAttribute::Table(INSTALL_TABLE)))
            && r.attributes.iter().any(|a| match a {
                RouteAttribute::Destination(d) => address(d) == Some(dst),
                _ => false,
            })
    })?;
    let gateway = found.attributes.iter().find_map(|a| match a {
        RouteAttribute::Gateway(g) => address(g),
        RouteAttribute::Via(RouteVia::Inet6(v6)) => Some(IpAddr::V6(*v6)),
        RouteAttribute::Via(RouteVia::Inet(v4)) => Some(IpAddr::V4(*v4)),
        _ => None,
    });
    let interface = found.attributes.iter().find_map(|a| match a {
        RouteAttribute::Oif(i) => Some(*i),
        _ => None,
    });
    Some((gateway, interface))
}

/// Adds (or replaces) a static route to `network/24` through `gateway` on
/// interface `oif`.
async fn route_v4(handle: &Handle, network: Ipv4Addr, gateway: IpAddr, oif: u32, onlink: bool) {
    let mut builder = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(network, 24)
        .output_interface(oif);
    builder = match gateway {
        IpAddr::V4(gateway) => builder.gateway(gateway),
        IpAddr::V6(gateway) => builder.via(gateway),
    };
    if onlink {
        builder = builder.onlink();
    }
    handle
        .route()
        .add(builder.build())
        .replace()
        .execute()
        .await
        .expect("add static route");
}

/// A resolution is installable as it stands: the kernel accepts it and the
/// route carries the resolving route's gateway and interface.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
#[allow(clippy::too_many_lines)] // one table, built once and probed case by case
async fn a_resolved_next_hop_can_be_installed() {
    let handle = connect();
    let link = "ironbgptest299a";
    // The link and its addresses; the writer it returns is for the main table.
    drop(
        writer_with_gateway(
            &handle,
            link,
            "10.66.3.1".parse().unwrap(),
            "fd66:3::1".parse().unwrap(),
        )
        .await,
    );
    let writer = FibWriter::new(INSTALL_TABLE, 20).expect("netlink socket");
    let index = InterfaceIndex::new(
        handle
            .link()
            .get()
            .match_name(link.to_string())
            .execute()
            .try_next()
            .await
            .expect("link lookup")
            .expect("link exists")
            .header
            .index,
    )
    .expect("a non-zero index");
    let (snap, task) = start_fib().await;

    // A static route, an onlink one, an IPv4 route through an IPv6 gateway,
    // and a negative route beneath a covering one.
    let oif = index.get();
    let v4 = |a: &str| a.parse::<Ipv4Addr>().unwrap();
    let any = |a: &str| a.parse::<IpAddr>().unwrap();
    route_v4(&handle, v4("10.99.2.0"), any("10.66.3.9"), oif, false).await;
    route_v4(&handle, v4("10.99.51.0"), any("169.254.9.9"), oif, true).await;
    route_v4(&handle, v4("10.99.113.0"), any("fd66:3::9"), oif, false).await;
    let mut blackhole = RouteMessageBuilder::<Ipv4Addr>::new()
        .destination_prefix(v4("10.99.2.66"), 32)
        .build();
    blackhole.header.kind = RouteType::BlackHole;
    handle
        .route()
        .add(blackhole.clone())
        .execute()
        .await
        .expect("add blackhole");
    let v6_static = RouteMessageBuilder::<Ipv6Addr>::new()
        .destination_prefix("2001:db8:299::".parse().unwrap(), 64)
        .gateway("fd66:3::9".parse().unwrap())
        .output_interface(oif)
        .build();
    handle
        .route()
        .add(v6_static)
        .execute()
        .await
        .expect("add IPv6 static route");
    eventually(&snap, "routes mirrored", |s| {
        count_v4(s, "10.99.2.0".parse().unwrap()) == 1
            && count_v4(s, "10.99.51.0".parse().unwrap()) == 1
            && count_v4(s, "10.99.113.0".parse().unwrap()) == 1
            && count_v4(s, "10.99.2.66".parse().unwrap()) == 1
            && count_v6(s, "2001:db8:299::".parse().unwrap()) == 1
    })
    .await;

    let via = |gateway: &str, onlink| ImmediateNextHop {
        gateway: gateway.parse().unwrap(),
        interface: Some(index),
        onlink,
    };
    // (NEXT_HOP, immediate next hop, attached)
    let cases_v4 = [
        ("10.66.3.7", via("10.66.3.7", false), true),
        ("10.99.2.10", via("10.66.3.9", false), false),
        ("10.99.51.10", via("169.254.9.9", true), false),
        ("10.99.113.10", via("fd66:3::9", false), false),
    ];
    for (n, (next_hop, expected, attached)) in cases_v4.into_iter().enumerate() {
        let resolution: Resolution = snap
            .read()
            .unwrap()
            .resolve_v4(next_hop.parse().unwrap())
            .unwrap_or_else(|| panic!("{next_hop} resolves"));
        assert_eq!(
            (resolution.next_hop, resolution.attached),
            (expected, attached),
            "{next_hop}"
        );
        let dst = Ipv4Addr::new(100, 99, u8::try_from(n).unwrap(), 0);
        writer
            .install_v4(dst, 24, resolution.next_hop)
            .await
            .unwrap();
        assert_eq!(
            installed_via(&handle, IpAddr::V4(dst), 24).await,
            Some((Some(expected.gateway), Some(index.get()))),
            "{next_hop}"
        );
        // What RFC 4271 §5.1.3 rules out: NEXT_HOP itself as the gateway.
        if !attached {
            let as_is = ImmediateNextHop::direct(next_hop.parse().unwrap());
            assert!(
                writer.install_v4(dst, 24, as_is).await.is_err(),
                "the kernel refuses {next_hop} as a gateway"
            );
        }
    }
    assert_eq!(
        snap.read()
            .unwrap()
            .resolve_v4("10.99.2.66".parse().unwrap()),
        None,
        "a blackholed next hop does not resolve"
    );

    for (next_hop, gateway, dst) in [
        ("fd66:3::7", "fd66:3::7", "2001:db8:a::"),
        ("2001:db8:299::10", "fd66:3::9", "2001:db8:b::"),
    ] {
        let resolution = snap
            .read()
            .unwrap()
            .resolve_v6(next_hop.parse().unwrap())
            .unwrap_or_else(|| panic!("{next_hop} resolves"));
        assert_eq!(resolution.next_hop, via(gateway, false), "{next_hop}");
        let dst: Ipv6Addr = dst.parse().unwrap();
        writer
            .install_v6(dst, 48, resolution.next_hop)
            .await
            .unwrap();
        assert_eq!(
            installed_via(&handle, IpAddr::V6(dst), 48).await,
            Some((Some(gateway.parse().unwrap()), Some(index.get()))),
            "{next_hop}"
        );
    }

    // The resolving route moves: the resolution follows it.
    route_v4(&handle, v4("10.99.2.0"), any("10.66.3.8"), oif, false).await;
    eventually(&snap, "the new gateway", |s| {
        s.resolve_v4("10.99.2.10".parse().unwrap())
            .is_some_and(|r| r.next_hop == via("10.66.3.8", false))
    })
    .await;
    task.abort();
    // The other tests share the namespace: removing the link takes the routes
    // through it, and the null route has none.
    handle
        .route()
        .del(blackhole)
        .execute()
        .await
        .expect("delete blackhole");
    handle.link().del(oif).execute().await.expect("delete link");
}

// ── The host's own addresses ────────────────────────────────────────────────

/// Waits until the kernel's table `local` has a route for `address`.
///
/// Adding an IPv6 address answers before that: the route is added by a work
/// item of the kernel's (`addrconf_dad_work`), without duplicate address
/// detection too.
async fn until_local(handle: &Handle, address: &str) {
    let address: IpAddr = address.parse().unwrap();
    let (request, destination) = match address {
        IpAddr::V4(v4) => (
            RouteMessageBuilder::<Ipv4Addr>::new().build(),
            RouteAddress::Inet(v4),
        ),
        IpAddr::V6(v6) => (
            RouteMessageBuilder::<Ipv6Addr>::new().build(),
            RouteAddress::Inet6(v6),
        ),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let routes: Vec<RouteMessage> = handle
            .route()
            .get(request.clone())
            .execute()
            .try_collect()
            .await
            .expect("route dump");
        if routes.iter().any(|r| {
            r.header.kind == RouteType::Local
                && r.attributes
                    .contains(&RouteAttribute::Destination(destination.clone()))
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "no local route for {address}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the
/// next hop." The kernel's own record of what is ours is table `local`; an
/// address counts from when it is assigned until it is removed, by name or with
/// its interface, in both families.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn an_address_assigned_to_the_host_is_not_a_next_hop_until_removed() {
    let handle = connect();
    let oif = dummy(&handle, "ironbgptest318").await;
    let add = |address: &str, len: u8| {
        let mut request = handle
            .address()
            .add(oif, address.parse::<IpAddr>().unwrap(), len);
        // No duplicate address detection: usable at once.
        request.message_mut().header.flags =
            netlink_packet_route::address::AddressHeaderFlags::Nodad;
        request.execute()
    };
    // The host's first addresses, whose subnets the ones under test are in.
    add("10.66.18.1", 24).await.expect("add IPv4 address");
    add("fd66:18::1", 64).await.expect("add IPv6 address");
    // What is under test is the first read of the table, so it must be there.
    until_local(&handle, "10.66.18.1").await;
    until_local(&handle, "fd66:18::1").await;
    let (snap, task) = start_fib().await;
    let ours = |s: &FibSnapshot, v4: &str, v6: &str| {
        [
            s.next_hop_v4(v4.parse().unwrap()) == Err(NoNextHop::ThisHost),
            s.next_hop_v6(v6.parse().unwrap()) == Err(NoNextHop::ThisHost),
        ]
    };
    {
        let s = snap.read().unwrap();
        assert_eq!(ours(&s, "10.66.18.1", "fd66:18::1"), [true; 2], "dumped");
        assert_eq!(ours(&s, "10.66.18.7", "fd66:18::7"), [false; 2]);
        assert!(s.next_hop_v4("10.66.18.7".parse().unwrap()).is_ok());
        assert!(s.next_hop_v6("fd66:18::7".parse().unwrap()).is_ok());
    }

    add("10.66.18.7", 32).await.expect("add IPv4 address");
    add("fd66:18::7", 128).await.expect("add IPv6 address");
    eventually(&snap, "the added addresses", |s| {
        ours(s, "10.66.18.7", "fd66:18::7") == [true; 2]
    })
    .await;

    let mut addresses = handle.address().get().set_link_index_filter(oif).execute();
    while let Some(message) = addresses.try_next().await.expect("address dump") {
        let added = [32, 128].contains(&message.header.prefix_len);
        if added {
            handle
                .address()
                .del(message)
                .execute()
                .await
                .expect("delete");
        }
    }
    eventually(&snap, "the removed addresses", |s| {
        s.next_hop_v4("10.66.18.7".parse().unwrap()).is_ok()
            && s.next_hop_v6("fd66:18::7".parse().unwrap()).is_ok()
    })
    .await;
    assert_eq!(
        ours(&snap.read().unwrap(), "10.66.18.1", "fd66:18::1"),
        [true; 2]
    );

    handle.link().del(oif).execute().await.expect("delete link");
    eventually(&snap, "the interface's addresses gone", |s| {
        !s.is_own_address("10.66.18.1".parse().unwrap())
            && !s.is_own_address("fd66:18::1".parse().unwrap())
    })
    .await;
    task.abort();
}

// ── Routes the writer did not install ───────────────────────────────────────
//
// RFC 4271 §3.2 leaves it to local policy "whether a BGP route should override
// a route to the same destination installed by another source". The writer's
// policy is that it does not: a static route, and another BGP speaker's, with
// the writer's own prefix, table and metric, survive everything it does.

/// `(protocol, gateway)` of every route in the main table for exactly this
/// prefix, in kernel order.
async fn holders(handle: &Handle, dst: IpAddr, len: u8) -> Vec<(RouteProtocol, Option<IpAddr>)> {
    let request = match dst {
        IpAddr::V4(_) => RouteMessageBuilder::<Ipv4Addr>::new().build(),
        IpAddr::V6(_) => RouteMessageBuilder::<Ipv6Addr>::new().build(),
    };
    let routes: Vec<RouteMessage> = handle
        .route()
        .get(request)
        .execute()
        .try_collect()
        .await
        .expect("route dump");
    let address = |a: &RouteAddress| match a {
        RouteAddress::Inet(v4) => Some(IpAddr::V4(*v4)),
        RouteAddress::Inet6(v6) => Some(IpAddr::V6(*v6)),
        _ => None,
    };
    routes
        .into_iter()
        .filter(|r| {
            r.header.destination_prefix_length == len
                && r.attributes.iter().any(|a| match a {
                    RouteAttribute::Destination(d) => address(d) == Some(dst),
                    _ => false,
                })
        })
        .map(|r| {
            let gateway = r.attributes.iter().find_map(|a| match a {
                RouteAttribute::Gateway(g) => address(g),
                _ => None,
            });
            (r.header.protocol, gateway)
        })
        .collect()
}

async fn remove_other(handle: &Handle, dst: IpAddr, len: u8, gw: IpAddr, protocol: RouteProtocol) {
    let message = match (dst, gw) {
        (IpAddr::V4(dst), IpAddr::V4(gw)) => RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(dst, len)
            .gateway(gw)
            .priority(20)
            .protocol(protocol)
            .build(),
        (IpAddr::V6(dst), IpAddr::V6(gw)) => RouteMessageBuilder::<Ipv6Addr>::new()
            .destination_prefix(dst, len)
            .gateway(gw)
            .priority(20)
            .protocol(protocol)
            .build(),
        _ => panic!("one family"),
    };
    handle
        .route()
        .del(message)
        .execute()
        .await
        .expect("remove another source's route");
}

/// Another source's route at the writer's metric.
async fn add_other(handle: &Handle, dst: IpAddr, len: u8, gw: IpAddr, protocol: RouteProtocol) {
    let message = match (dst, gw) {
        (IpAddr::V4(dst), IpAddr::V4(gw)) => RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(dst, len)
            .gateway(gw)
            .priority(20)
            .protocol(protocol)
            .build(),
        (IpAddr::V6(dst), IpAddr::V6(gw)) => RouteMessageBuilder::<Ipv6Addr>::new()
            .destination_prefix(dst, len)
            .gateway(gw)
            .priority(20)
            .protocol(protocol)
            .build(),
        _ => panic!("one family"),
    };
    handle
        .route()
        .add(message)
        .execute()
        .await
        .expect("add another source's route");
}

async fn set(writer: &FibWriter, dst: IpAddr, len: u8, gw: Option<IpAddr>) {
    // The result is not the point here: what is left in the kernel is.
    let _ = match (dst, gw) {
        (IpAddr::V4(dst), Some(gw)) => {
            writer
                .install_v4(dst, len, ImmediateNextHop::direct(gw))
                .await
        }
        (IpAddr::V6(dst), Some(gw)) => {
            writer
                .install_v6(dst, len, ImmediateNextHop::direct(gw))
                .await
        }
        (IpAddr::V4(dst), None) => writer.install_blackhole_v4(dst, len).await,
        (IpAddr::V6(dst), None) => writer.install_blackhole_v6(dst, len).await,
    };
}

async fn withdraw(writer: &FibWriter, dst: IpAddr, len: u8) {
    match dst {
        IpAddr::V4(dst) => writer.withdraw_v4(dst, len).await.unwrap(),
        IpAddr::V6(dst) => writer.withdraw_v6(dst, len).await.unwrap(),
    }
}

/// Announce, update, null route and withdraw over a route of `protocol`.
async fn another_sources_route_survives(link: &str, protocol: RouteProtocol, net: u8) {
    let handle = connect();
    let writer = writer_with_gateway(
        &handle,
        link,
        format!("10.67.{net}.1").parse().unwrap(),
        format!("fd67:{net}::1").parse().unwrap(),
    )
    .await;
    for (dst, len, theirs, ours) in [
        (
            format!("198.19.{net}.0"),
            24,
            format!("10.67.{net}.9"),
            [format!("10.67.{net}.2"), format!("10.67.{net}.3")],
        ),
        (
            format!("2001:db8:67{net:02}::"),
            48,
            format!("fd67:{net}::9"),
            [format!("fd67:{net}::2"), format!("fd67:{net}::3")],
        ),
    ] {
        let dst: IpAddr = dst.parse().unwrap();
        let theirs: IpAddr = theirs.parse().unwrap();
        let [first, second] = ours.map(|a| a.parse::<IpAddr>().unwrap());
        add_other(&handle, dst, len, theirs, protocol).await;
        let untouched = [(protocol, Some(theirs))];

        set(&writer, dst, len, Some(first)).await;
        assert_eq!(holders(&handle, dst, len).await, untouched, "announce");
        set(&writer, dst, len, Some(second)).await;
        assert_eq!(holders(&handle, dst, len).await, untouched, "update");
        set(&writer, dst, len, None).await;
        assert_eq!(holders(&handle, dst, len).await, untouched, "null route");
        withdraw(&writer, dst, len).await;
        assert_eq!(holders(&handle, dst, len).await, untouched, "withdraw");

        // The conflict is reported, and the install works once it has gone.
        let refused = match (dst, first) {
            (IpAddr::V4(dst), gw) => {
                writer
                    .install_v4(dst, len, ImmediateNextHop::direct(gw))
                    .await
            }
            (IpAddr::V6(dst), gw) => {
                writer
                    .install_v6(dst, len, ImmediateNextHop::direct(gw))
                    .await
            }
        };
        assert_eq!(
            refused.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        remove_other(&handle, dst, len, theirs, protocol).await;
        set(&writer, dst, len, Some(first)).await;
        assert_eq!(
            holders(&handle, dst, len).await,
            [(RouteProtocol::Bgp, Some(first))]
        );
        withdraw(&writer, dst, len).await;
    }
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn a_static_route_survives_the_writer() {
    another_sources_route_survives("ironbgptestownA", RouteProtocol::Static, 40).await;
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn another_bgp_speakers_route_survives_the_writer() {
    another_sources_route_survives("ironbgptestownB", RouteProtocol::Bgp, 41).await;
}

// ── Issue #300: a table of one's own to install into ────────────────────────

/// Next hops may be resolved against `main` while routes go elsewhere. What
/// startup reports follows the table installed into.
#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn bgp_routes_are_those_of_the_installed_table_alone() {
    assert_disposable_namespace(&connect()).await;
    let main = FibWriter::new(RT_TABLE_MAIN, 20).expect("netlink socket");
    let own = FibWriter::new(4300, 20).expect("netlink socket");
    let others4: Ipv4Addr = "198.19.30.0".parse().unwrap();
    let ours4: Ipv4Addr = "198.19.31.0".parse().unwrap();
    let others6: Ipv6Addr = "2001:db8:30::".parse().unwrap();
    let ours6: Ipv6Addr = "2001:db8:31::".parse().unwrap();
    main.install_blackhole_v4(others4, 24).await.unwrap();
    main.install_blackhole_v6(others6, 48).await.unwrap();
    own.install_blackhole_v4(ours4, 24).await.unwrap();
    own.install_blackhole_v6(ours6, 48).await.unwrap();

    let (v4, v6) = own.bgp_routes().await.unwrap();
    assert_eq!(v4, [(ours4, 24)]);
    assert_eq!(v6, [(ours6, 48)]);

    main.withdraw_v4(others4, 24).await.unwrap();
    main.withdraw_v6(others6, 48).await.unwrap();
    own.withdraw_v4(ours4, 24).await.unwrap();
    own.withdraw_v6(ours6, 48).await.unwrap();
}

// ── Issue #185: cached path MTUs are not routes ─────────────────────────────
//
// When a router reports a smaller path MTU, or a redirect, the kernel keeps it
// as an exception to the route it used, for that one destination and for a
// limited time. A dump lists each one after its route, as a host route with
// RTM_F_CLONED (rtnetlink(7): "the route is cloned from another route"), unless
// the socket asked for strict checking (Linux 5.3+: `inet_dump_fib`,
// `inet6_dump_fib`). Nothing is notified when one is made, expires or goes with
// its route.

/// Delivers an ICMP error saying that a UDP datagram from `from` to `to` did
/// not fit a link of MTU 1300, as the router before that link sends it (RFC
/// 1191 §4, RFC 4443 §3.2). It arrives over `lo`, which must be up. The
/// kernel accepts it only for a socket that could have sent the datagram, so
/// that socket is returned, to be kept until the exception is seen.
fn report_path_mtu(from: IpAddr, to: IpAddr) -> std::net::UdpSocket {
    use socket2::{Domain, Protocol, Socket, Type};

    const MTU: u16 = 1300;
    const DATAGRAM: u16 = 1400;
    const UDP: u8 = 17;
    let socket = std::net::UdpSocket::bind((from, 0)).expect("bind UDP");
    socket.connect((to, 9)).expect("connect UDP");
    let port = socket.local_addr().unwrap().port();

    let (domain, protocol, mut message) = match (from, to) {
        (IpAddr::V4(from), IpAddr::V4(to)) => {
            // Destination unreachable, fragmentation needed; checksum below.
            let mut m = vec![3, 4, 0, 0, 0, 0];
            m.extend(MTU.to_be_bytes());
            m.extend([0x45, 0]);
            m.extend((20 + DATAGRAM).to_be_bytes());
            m.extend([0, 0, 0x40, 0, 63, UDP, 0, 0]);
            m.extend(from.octets());
            m.extend(to.octets());
            (Domain::IPV4, Protocol::ICMPV4, m)
        }
        (IpAddr::V6(from), IpAddr::V6(to)) => {
            // Packet Too Big; the kernel fills in an ICMPv6 checksum.
            let mut m = vec![2, 0, 0, 0];
            m.extend(u32::from(MTU).to_be_bytes());
            m.extend([0x60, 0, 0, 0]);
            m.extend(DATAGRAM.to_be_bytes());
            m.extend([UDP, 63]);
            m.extend(from.octets());
            m.extend(to.octets());
            (Domain::IPV6, Protocol::ICMPV6, m)
        }
        _ => panic!("{from} and {to} are of different families"),
    };
    message.extend(port.to_be_bytes());
    message.extend(9u16.to_be_bytes());
    message.extend(DATAGRAM.to_be_bytes());
    message.extend([0, 0]);
    if from.is_ipv4() {
        let mut sum: u32 = message
            .chunks(2)
            .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
            .sum();
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let checksum = !u16::try_from(sum).unwrap();
        message[2..4].copy_from_slice(&checksum.to_be_bytes());
    }
    Socket::new(domain, Type::RAW, Some(protocol))
        .expect("raw socket (needs CAP_NET_RAW)")
        .send_to(&message, &std::net::SocketAddr::new(from, 0).into())
        .expect("send ICMP");
    socket
}

/// Waits until a plain dump lists an exception for `dst`: without one, the
/// test would show nothing.
async fn until_cached(handle: &Handle, dst: IpAddr) {
    let (request, destination) = match dst {
        IpAddr::V4(a) => (
            RouteMessageBuilder::<Ipv4Addr>::new().build(),
            RouteAddress::Inet(a),
        ),
        IpAddr::V6(a) => (
            RouteMessageBuilder::<Ipv6Addr>::new().build(),
            RouteAddress::Inet6(a),
        ),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let routes: Vec<RouteMessage> = handle
            .route()
            .get(request.clone())
            .execute()
            .try_collect()
            .await
            .expect("route dump");
        if routes.iter().any(|r| {
            r.header.flags.contains(RouteFlags::Cloned)
                && r.attributes
                    .contains(&RouteAttribute::Destination(destination.clone()))
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the kernel lists no exception for {dst} (it does from Linux 5.3)"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// One family's addresses for the exception tests: the host's own, and an IGP
/// and a BGP prefix, each with the destination whose path MTU is reported.
struct Exceptions {
    link: &'static str,
    other_link: &'static str,
    ours: &'static str,
    len: u8,
    igp: [&'static str; 2],
    bgp: [&'static str; 2],
}

/// Mirrored, an exception would keep a next hop reachable after the route it
/// belongs to is gone, since no notification removes it; and one of a BGP route
/// would count as an IGP route (IPv4, where the kernel gives no protocol for it)
/// or as one more BGP route (IPv6).
async fn exceptions_are_not_routes(plan: Exceptions) {
    let handle = connect();
    let oif = dummy(&handle, plan.link).await;
    let lo = LinkUnspec::new_with_index(1).up().build();
    handle.link().set(lo).execute().await.expect("lo up");
    let [ours, igp, igp_host, bgp, bgp_host] = [
        plan.ours,
        plan.igp[0],
        plan.igp[1],
        plan.bgp[0],
        plan.bgp[1],
    ]
    .map(|a| a.parse::<IpAddr>().unwrap());
    let len = plan.len;
    let mut address = handle.address().add(oif, ours, len);
    address.message_mut().header.flags = netlink_packet_route::address::AddressHeaderFlags::Nodad;
    address.execute().await.expect("add address");
    until_local(&handle, plan.ours).await;
    add_unicast(&handle, igp, len, oif, 10).await;
    let bgp_route = match bgp {
        IpAddr::V4(a) => v4_route(a, None, oif, RouteProtocol::Bgp),
        IpAddr::V6(a) => RouteMessageBuilder::<Ipv6Addr>::new()
            .destination_prefix(a, len)
            .output_interface(oif)
            .priority(10)
            .protocol(RouteProtocol::Bgp)
            .build(),
    };
    new_route_with_flags(&handle, bgp_route, NLM_F_CREATE).await;

    // One snapshot from before the exceptions, which reads the table again when
    // a link goes down, and one that starts with them there.
    let (resynced, mut status, resynced_task) = start_built_fib(main_table()).await;
    let _senders = [igp_host, bgp_host].map(|host| report_path_mtu(ours, host));
    until_cached(&handle, igp_host).await;
    until_cached(&handle, bgp_host).await;
    let before = status.borrow().resyncs();
    let other = dummy(&handle, plan.other_link).await;
    let deleted = handle.link().del(other).execute().await;
    deleted.expect("delete link");
    wait_status(&mut status, "a resync", |s| {
        s.health().is_ready() && s.resyncs() > before
    })
    .await;
    let (started, started_task) = start_fib().await;
    let snapshots = [("resynced", &resynced), ("started", &started)];
    for (name, snap) in snapshots {
        let s = snap.read().unwrap();
        assert_eq!(count(&s, igp), 1, "{name}: the IGP route");
        assert!(reachable(&s, igp_host), "{name}: through the IGP route");
        assert!(
            !reachable(&s, bgp_host),
            "{name}: only a BGP route leads there"
        );
        assert_eq!(count(&s, igp_host), 0, "{name}: the exception is no route");
    }

    let writer = FibWriter::new(RT_TABLE_MAIN, 20).expect("netlink socket");
    let (v4, v6) = writer.bgp_routes().await.unwrap();
    let listed: Vec<IpAddr> = v4
        .into_iter()
        .map(|(a, _)| IpAddr::V4(a))
        .chain(v6.into_iter().map(|(a, _)| IpAddr::V6(a)))
        .filter(|a| [bgp, bgp_host].contains(a))
        .collect();
    assert_eq!(listed, [bgp], "the BGP routes listed");

    del_unicast(&handle, igp, len, oif, 10).await;
    for (name, snap) in snapshots {
        eventually(snap, "the IGP route gone", |s| count(s, igp) == 0).await;
        let gone = [(igp_host, Err(libc::ENETUNREACH))];
        assert_agrees(&handle, snap, &gone, name).await;
    }
    resynced_task.abort();
    started_task.abort();
    handle.link().del(oif).execute().await.expect("delete link");
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn an_ipv4_path_mtu_exception_is_not_a_route() {
    exceptions_are_not_routes(Exceptions {
        link: "ironbgptest185a",
        other_link: "ironbgptest185c",
        ours: "10.185.0.1",
        len: 24,
        igp: ["10.185.1.0", "10.185.1.5"],
        bgp: ["10.185.2.0", "10.185.2.5"],
    })
    .await;
}

#[tokio::test]
#[ignore = "needs CAP_NET_ADMIN in a disposable network namespace; see module docs"]
async fn an_ipv6_path_mtu_exception_is_not_a_route() {
    exceptions_are_not_routes(Exceptions {
        link: "ironbgptest185b",
        other_link: "ironbgptest185d",
        ours: "2001:db8:185::1",
        len: 64,
        igp: ["2001:db8:185:1::", "2001:db8:185:1::5"],
        bgp: ["2001:db8:185:2::", "2001:db8:185:2::5"],
    })
    .await;
}
