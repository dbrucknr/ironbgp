//! Netlink input the snapshot cannot use, and writer input the kernel would
//! refuse, all handled without the kernel.
//!
//! The expectations come from netlink(7) and rtnetlink(7) and from the
//! documented contracts of this module, not from the code:
//!
//! - netlink(7): "`NLMSG_ERROR` ... An error code of 0 indicates an ACK", and
//!   a dump ends with `NLMSG_DONE`. Neither an ACK nor a `NLMSG_NOOP` is a
//!   route or a failure.
//! - rtnetlink(7): `RTM_NEWROUTE` / `RTM_DELROUTE` are the route messages;
//!   `rtm_family` names the family. A route of another family (MPLS, say), a
//!   route in another table, or one whose identity cannot be represented
//!   (table 0, a prefix with host bits set) must leave the IPv4/IPv6 snapshot
//!   as it is, not be tracked wrongly.
//! - A default route carries no `RTA_DST` (`fib_dump_info` omits it for a
//!   zero-length prefix), so a BGP default route is `0.0.0.0/0` / `::/0`.
//! - rtnetlink(7): "`RTM_F_CLONED`: The route is cloned from another route". A
//!   dump lists a cached path MTU or redirect as a host route with this flag,
//!   for IPv4 without the route's protocol (`rt_fill_info`), for IPv6 with it
//!   (`rt6_fill_node`). It is not a route anyone configured, and no
//!   notification reports its end.
//! - [`FibWriter::install_v6`]: "`InvalidInput` for an IPv4 gateway, which
//!   Linux does not accept on an IPv6 route."

use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};

use futures::{executor::block_on, stream};
use netlink_packet_core::{
    ErrorMessage, NLM_F_APPEND, NLM_F_REPLACE, NetlinkHeader, NetlinkMessage, NetlinkPayload,
};
use netlink_packet_route::{
    AddressFamily, RouteNetlinkMessage,
    route::{RouteAddress, RouteAttribute, RouteFlags, RouteMessage, RouteProtocol, RouteType},
};

use super::{
    FibSnapshot, FibWriter, ImmediateNextHop, Keep, apply_del, apply_dumped, apply_new,
    bgp_route_v4, bgp_route_v6, notification, read_dump, wanted_set,
};

fn route(family: AddressFamily, protocol: RouteProtocol, prefix_len: u8) -> RouteMessage {
    let mut msg = RouteMessage::default();
    msg.header.address_family = family;
    msg.header.kind = RouteType::Unicast;
    msg.header.protocol = protocol;
    msg.header.destination_prefix_length = prefix_len;
    msg.header.table = 254;
    msg.attributes.push(RouteAttribute::Priority(10));
    msg
}

fn v4(network: &str, prefix_len: u8) -> RouteMessage {
    let mut msg = route(AddressFamily::Inet, RouteProtocol::Ospf, prefix_len);
    msg.attributes
        .push(RouteAttribute::Destination(RouteAddress::Inet(
            network.parse().unwrap(),
        )));
    msg
}

fn v6(network: &str, prefix_len: u8) -> RouteMessage {
    let mut msg = route(AddressFamily::Inet6, RouteProtocol::Ospf, prefix_len);
    msg.attributes
        .push(RouteAttribute::Destination(RouteAddress::Inet6(
            network.parse().unwrap(),
        )));
    msg
}

fn header_only(
    payload: NetlinkPayload<RouteNetlinkMessage>,
) -> NetlinkMessage<RouteNetlinkMessage> {
    NetlinkMessage::new(NetlinkHeader::default(), payload)
}

fn done() -> NetlinkMessage<RouteNetlinkMessage> {
    header_only(NetlinkPayload::Done(
        netlink_packet_core::DoneMessage::default(),
    ))
}

/// An ACK (an `NLMSG_ERROR` with code 0) and a `NLMSG_NOOP` in a dump are
/// neither routes nor failures: the dump completes at `NLMSG_DONE`.
#[test]
fn a_dump_skips_acks_and_noops() {
    let mut snap = FibSnapshot::new();
    let msgs = vec![
        header_only(NetlinkPayload::Error(ErrorMessage::default())),
        header_only(NetlinkPayload::Noop),
        NetlinkMessage::from(RouteNetlinkMessage::NewRoute(v4("10.0.0.0", 8))),
        done(),
    ];
    let result = block_on(read_dump(stream::iter(msgs), &mut snap, 254, Keep::All));
    assert!(!result.expect("a complete dump"), "not interrupted");
    assert_eq!(snap.routes_v4().count(), 1);
}

/// Multicast messages that are not route changes are ignored.
#[test]
fn non_route_multicast_messages_are_not_notifications() {
    assert!(notification(done(), 254).is_none());
    assert!(notification(header_only(NetlinkPayload::Noop), 254).is_none());
    let link = NetlinkMessage::from(RouteNetlinkMessage::NewLink(
        netlink_packet_route::link::LinkMessage::default(),
    ));
    assert!(notification(link, 254).is_none());
}

/// A route of a family the snapshot does not track changes nothing, whichever
/// way it arrives.
#[test]
fn a_route_of_another_family_changes_nothing() {
    let mut mpls = v4("10.0.0.0", 8);
    mpls.header.address_family = AddressFamily::Mpls;
    let mut snap = FibSnapshot::new();
    assert!(!apply_dumped(&mut snap, &mpls, 254));
    assert!(!apply_new(&mut snap, &mpls, 0, 254));
    assert!(!apply_del(&mut snap, &mpls, 254));
    assert_eq!(snap, FibSnapshot::new());
}

/// `msg` as the kernel lists something it cached under the same identity:
/// `RTM_F_CLONED` is 0x200 in `<linux/rtnetlink.h>`.
fn cached(mut msg: RouteMessage) -> RouteMessage {
    msg.header.flags = RouteFlags::from_bits_retain(0x200);
    msg
}

/// A cached exception changes nothing, whichever way it arrives, not even a
/// configured host route with the same identity.
#[test]
fn a_cached_exception_is_not_a_route() {
    for host_route in [v4("192.0.2.1", 32), v6("2001:db8::1", 128)] {
        let exception = cached(host_route.clone());
        let mut snap = FibSnapshot::new();
        assert!(!apply_dumped(&mut snap, &exception, 254));
        for flags in [0, NLM_F_APPEND, NLM_F_REPLACE] {
            assert!(!apply_new(&mut snap, &exception, flags, 254));
        }
        assert_eq!(snap, FibSnapshot::new());

        assert!(apply_new(&mut snap, &host_route, 0, 254));
        assert!(!apply_del(&mut snap, &exception, 254));
        assert_eq!(snap.routes_v4().count() + snap.routes_v6().count(), 1);
    }
}

/// An exception to a BGP route is not one more BGP route.
#[test]
fn a_cached_exception_to_a_bgp_route_is_not_reported() {
    let bgp_v4 = route(AddressFamily::Inet, RouteProtocol::Bgp, 32);
    let bgp_v6 = route(AddressFamily::Inet6, RouteProtocol::Bgp, 128);
    assert!(bgp_route_v4(&bgp_v4, 254).is_some());
    assert!(bgp_route_v6(&bgp_v6, 254).is_some());
    assert_eq!(bgp_route_v4(&cached(bgp_v4), 254), None);
    assert_eq!(bgp_route_v6(&cached(bgp_v6), 254), None);
}

/// The re-read of a sibling set takes no exception for it, which a kernel
/// without strict checking may list.
#[test]
fn a_reread_ignores_cached_exceptions() {
    let set = v6("2001:db8::1", 128);
    let mut snap = FibSnapshot::new();
    assert!(apply_dumped(&mut snap, &set, 254));
    let wanted: HashSet<_> = snap.routes_v6().map(|r| r.slot).collect();
    assert!(wanted_set(&set, &wanted).is_some());
    assert!(wanted_set(&cached(set), &wanted).is_none());
}

/// A deletion from a table that is not tracked leaves the tracked route.
#[test]
fn a_deletion_in_another_table_leaves_the_tracked_route() {
    let mut snap = FibSnapshot::new();
    assert!(apply_new(&mut snap, &v4("10.0.0.0", 8), 0, 254));
    let mut elsewhere = v4("10.0.0.0", 8);
    elsewhere.header.table = 100;
    assert!(!apply_del(&mut snap, &elsewhere, 254));
    assert_eq!(snap.routes_v4().count(), 1);
}

/// An IPv6 route whose identity cannot be represented, whether its table is 0
/// or its source prefix has host bits set, is not tracked.
#[test]
fn an_unrepresentable_ipv6_route_is_not_tracked() {
    let mut table_zero = v6("2001:db8::", 32);
    table_zero.header.table = 0;
    let mut snap = FibSnapshot::new();
    assert!(!apply_dumped(&mut snap, &table_zero, 0));
    assert!(!apply_new(&mut snap, &table_zero, 0, 0));

    let mut host_bits = v6("2001:db8::", 32);
    host_bits.header.source_prefix_length = 32;
    host_bits
        .attributes
        .push(RouteAttribute::Source(RouteAddress::Inet6(
            "2001:db8::1".parse().unwrap(),
        )));
    assert!(!apply_dumped(&mut snap, &host_bits, 254));
    assert!(!apply_new(&mut snap, &host_bits, 0, 254));
    assert_eq!(snap.routes_v6().count(), 0);
}

/// A BGP default route has no `RTA_DST`; it is reported as the zero prefix.
#[test]
fn a_bgp_default_route_is_reported_as_the_zero_prefix() {
    let default_v4 = route(AddressFamily::Inet, RouteProtocol::Bgp, 0);
    assert_eq!(
        bgp_route_v4(&default_v4, 254),
        Some((Ipv4Addr::UNSPECIFIED, 0))
    );
    let default_v6 = route(AddressFamily::Inet6, RouteProtocol::Bgp, 0);
    assert_eq!(
        bgp_route_v6(&default_v6, 254),
        Some((Ipv6Addr::UNSPECIFIED, 0))
    );
}

/// The re-read of IPv6 sibling sets ignores IPv4 messages in its reply.
#[test]
fn a_reread_ignores_ipv4_messages() {
    let wanted = HashSet::new();
    assert!(wanted_set(&v4("10.0.0.0", 8), &wanted).is_none());
}

/// An IPv6 route with an IPv4 gateway is refused before anything is sent.
#[tokio::test]
async fn an_ipv6_install_with_an_ipv4_gateway_is_invalid_input() {
    // Opening a netlink socket needs no privilege; nothing reaches the kernel.
    let writer = FibWriter::new(254, 20).expect("netlink socket");
    let gateway = ImmediateNextHop::direct(Ipv4Addr::new(192, 0, 2, 1).into());
    let err = writer
        .install_v6("2001:db8::".parse().unwrap(), 32, gateway)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}
