//! Linux netlink adapters: [`FibWriter`] installs and withdraws BGP-learned
//! routes via rtnetlink, and [`NetlinkSource`] is the kernel side of the
//! snapshot supervisor's port (`supervisor.rs`).

use std::{
    collections::HashSet,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU32,
    sync::Arc,
};

use futures::{
    Stream, StreamExt,
    channel::mpsc::{TryRecvError, UnboundedReceiver},
};
use netlink_packet_core::{
    ErrorMessage, NLM_F_ACK, NLM_F_APPEND, NLM_F_CREATE, NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_EXCL,
    NLM_F_REPLACE, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload, Nla,
};
use netlink_packet_route::{
    AddressFamily, RouteNetlinkMessage,
    route::{
        RouteAddress, RouteAttribute, RouteFlags, RouteHeader, RouteMessage, RouteNextHop,
        RouteNextHopFlags, RouteProtocol, RouteScope, RouteType, RouteVia,
    },
};
use rtnetlink::{
    MulticastGroup, RouteMessageBuilder,
    sys::{AsyncSocket, SocketAddr},
};
use tokio::task::JoinHandle;

use super::{
    BgpRoutes, Change, FibSnapshot, FibWrite, Forwarding, ImmediateNextHop, Ipv4Prefix, Ipv6Prefix,
    KernelRouteV4, KernelRouteV6, MultipathLeg, NextHopPath, NextHopV4, NextHopV6, Position,
    RT_TABLE_LOCAL, RouteMirror, RoutePreference, RouteSlotV4, RouteSlotV6, TableId,
    flush::{FlushFeed, FlushNotice},
    owned::{OwnedRoute, Ownership, RouteCount, RouteLedger, RouteOps},
    route::{RTN_LOCAL, tracked_kind},
    supervisor::{
        DumpError, DumpReport, Family, Keep, Notification, Received, RereadFilter, RouteFeed,
        RouteSource, RouteUpdate,
    },
};

// ── FibWriter ─────────────────────────────────────────────────────────────────

/// Writes BGP-learned routes into the kernel FIB via rtnetlink.
///
/// All routes are tagged `RTPROT_BGP`, and the writer changes only routes it
/// added itself: see [Ownership](crate::fib#routes-the-writer-did-not-add).
/// Where another route holds a prefix at the writer's metric, an install fails
/// with [`io::ErrorKind::AlreadyExists`] and a withdrawal does nothing.
pub struct FibWriter {
    kernel: NetlinkRoutes,
    own: Ownership,
    table: u32,
}

impl FibWriter {
    /// Opens a netlink connection and returns a `FibWriter` for `table` / `metric`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the netlink socket cannot be created.
    pub fn new(table: u32, metric: u32) -> std::io::Result<Self> {
        let (mut conn, handle, _) = rtnetlink::new_connection()?;
        // For `bgp_routes`; see `read_replies`.
        conn.set_forward_done(true);
        tokio::spawn(conn);
        Ok(Self {
            kernel: NetlinkRoutes { handle },
            own: Ownership::new(table, metric),
            table,
        })
    }

    /// Reports every route added and given up to `ledger`.
    #[must_use]
    pub fn with_ledger(mut self, ledger: Arc<dyn RouteLedger>) -> Self {
        self.own.set_ledger(ledger);
        self
    }

    /// Removes a route an earlier writer recorded as its own, if the kernel
    /// still holds exactly that route. Returns whether it did.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the netlink call fails.
    pub async fn remove_left_behind(&self, route: &OwnedRoute) -> io::Result<bool> {
        self.own.remove_left_behind(&self.kernel, route).await
    }

    /// Returns every `RTPROT_BGP` route in this writer's table as
    /// `(network, prefix_len)` pairs, whoever added it.
    ///
    /// For reporting: the tag does not show that a route is this writer's.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the netlink dump fails, or ends before the
    /// kernel has listed every route ([`io::ErrorKind::ConnectionAborted`]),
    /// or may have missed some ([`io::ErrorKind::Interrupted`]).
    pub async fn bgp_routes(&self) -> io::Result<BgpRoutes> {
        let v4 = list_routes(self.kernel.dump(Family::V4)?, |m| {
            bgp_route_v4(m, self.table)
        });
        let v4 = v4.await?;
        let v6 = list_routes(self.kernel.dump(Family::V6)?, |m| {
            bgp_route_v6(m, self.table)
        });
        Ok((v4, v6.await?))
    }

    /// Makes the writer's route for an IPv4 prefix go to `next_hop`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] if another route holds the prefix at
    /// the writer's metric; otherwise any netlink error.
    pub async fn install_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        let forwarding = Forwarding::Via(next_hop);
        self.own
            .set(&self.kernel, dst.into(), prefix_len, forwarding)
            .await
    }

    /// Removes the writer's route for an IPv4 prefix, unicast or null, if it
    /// has one.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the netlink call fails.
    pub async fn withdraw_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> std::io::Result<()> {
        self.own.remove(&self.kernel, dst.into(), prefix_len).await
    }

    /// IPv6 counterpart of [`install_v4`](Self::install_v4).
    ///
    /// # Errors
    ///
    /// As [`install_v4`](Self::install_v4), and `InvalidInput` for an IPv4
    /// gateway, which Linux does not accept on an IPv6 route.
    pub async fn install_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        if next_hop.gateway.is_ipv4() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an IPv6 route cannot have an IPv4 gateway",
            ));
        }
        let forwarding = Forwarding::Via(next_hop);
        self.own
            .set(&self.kernel, dst.into(), prefix_len, forwarding)
            .await
    }

    /// IPv6 counterpart of [`withdraw_v4`](Self::withdraw_v4).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the netlink call fails.
    pub async fn withdraw_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> std::io::Result<()> {
        self.own.remove(&self.kernel, dst.into(), prefix_len).await
    }
}

impl FibWrite for FibWriter {
    fn prepare(&self, changes: &[Change]) -> io::Result<()> {
        self.own.prepare(changes)
    }

    fn recover(&self) -> io::Result<()> {
        self.own.recover()
    }

    fn unfinished(&self) -> bool {
        self.own.unfinished()
    }

    async fn cleanup(&self) -> io::Result<Vec<(IpAddr, u8)>> {
        self.own.cleanup(&self.kernel).await
    }

    fn held_prefixes(&self) -> Vec<(IpAddr, u8)> {
        let mut prefixes: Vec<(IpAddr, u8)> = self
            .own
            .held_routes()
            .into_iter()
            .map(|route| (route.destination, route.prefix_len))
            .collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        prefixes
    }

    fn held_count(&self) -> RouteCount {
        self.own.held_count()
    }

    async fn install_v4(
        &self,
        dst: Ipv4Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> io::Result<()> {
        self.install_v4(dst, prefix_len, next_hop).await
    }

    async fn withdraw_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> io::Result<()> {
        self.withdraw_v4(dst, prefix_len).await
    }

    async fn install_v6(
        &self,
        dst: Ipv6Addr,
        prefix_len: u8,
        next_hop: ImmediateNextHop,
    ) -> io::Result<()> {
        self.install_v6(dst, prefix_len, next_hop).await
    }

    async fn withdraw_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> io::Result<()> {
        self.withdraw_v6(dst, prefix_len).await
    }

    async fn install_blackhole_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> io::Result<()> {
        self.own
            .set(&self.kernel, dst.into(), prefix_len, Forwarding::Blackhole)
            .await
    }

    async fn withdraw_blackhole_v4(&self, dst: Ipv4Addr, prefix_len: u8) -> io::Result<()> {
        self.withdraw_v4(dst, prefix_len).await
    }

    async fn install_blackhole_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> io::Result<()> {
        self.own
            .set(&self.kernel, dst.into(), prefix_len, Forwarding::Blackhole)
            .await
    }

    async fn withdraw_blackhole_v6(&self, dst: Ipv6Addr, prefix_len: u8) -> io::Result<()> {
        self.withdraw_v6(dst, prefix_len).await
    }
}

// ── Snapshot supervisor port ──────────────────────────────────────────────────

/// Opens `NETLINK_ROUTE` sockets subscribed to `RTNLGRP_IPV4_ROUTE` and
/// `RTNLGRP_IPV6_ROUTE`, tracking routing `table` (0 for all tables), each with
/// a second socket for the flushes those groups do not report ([`FlushFeed`]).
pub(super) struct NetlinkSource {
    table: u32,
    receive_buffer: Option<NonZeroU32>,
}

impl NetlinkSource {
    pub(super) fn new(table: u32, receive_buffer: Option<NonZeroU32>) -> Self {
        Self {
            table,
            receive_buffer,
        }
    }
}

impl RouteSource for NetlinkSource {
    type Feed = NetlinkFeed;

    /// Must be called inside a tokio runtime: the connection task is spawned.
    fn connect(&mut self) -> io::Result<NetlinkFeed> {
        let flushes = FlushFeed::connect()?;
        // Subscribing before any dump is sent means every change made while a
        // dump runs is also notified on this socket.
        let (mut conn, handle, events) = rtnetlink::new_multicast_connection(&[
            MulticastGroup::Ipv4Route,
            MulticastGroup::Ipv6Route,
        ])?;
        // netlink-proto 0.12 does not pass NLMSG_DONE on by default; without
        // it a dump that stops because the connection ended looks the same as
        // a complete one (see `read_dump`).
        conn.set_forward_done(true);
        if let Some(bytes) = self.receive_buffer {
            let bytes = libc::c_int::try_from(bytes.get()).unwrap_or(libc::c_int::MAX);
            conn.socket_mut().socket_mut().set_rx_buf_sz(bytes)?;
        }
        Ok(NetlinkFeed {
            handle,
            events,
            flushes,
            table: self.table,
            _connection: AbortOnDrop(tokio::spawn(conn)),
        })
    }
}

/// Aborts the connection task when the feed is dropped, so a replaced
/// connection never lingers.
pub(super) struct AbortOnDrop(pub(super) JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One supervised netlink connection.
///
/// The connection task reads the socket and forwards multicast messages to
/// `events`. When it finishes (a receive error other than `ENOBUFS`, a send
/// error) the sender is dropped and `events` ends,
/// which is how connection loss reaches the supervisor. The end of `flushes`
/// ends the feed the same way.
pub(super) struct NetlinkFeed {
    handle: rtnetlink::Handle,
    events: UnboundedReceiver<(NetlinkMessage<RouteNetlinkMessage>, SocketAddr)>,
    flushes: FlushFeed,
    table: u32,
    _connection: AbortOnDrop,
}

impl RouteFeed for NetlinkFeed {
    type Update = NetlinkRouteUpdate;

    async fn next(&mut self) -> Option<Notification<NetlinkRouteUpdate>> {
        // `UnboundedReceiver::next` is cancel safe. The order between the two
        // sockets does not matter: a flush only asks for a dump.
        loop {
            let (msg, _) = tokio::select! {
                biased;
                notice = self.flushes.next() => return notice.map(Notification::from),
                message = self.events.next() => message?,
            };
            if let Some(n) = notification(msg, self.table) {
                return Some(n);
            }
        }
    }

    fn try_next(&mut self) -> Received<NetlinkRouteUpdate> {
        match self.flushes.try_next() {
            Ok(notice) => return Received::Notification(notice.into()),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Closed) => return Received::Closed,
        }
        loop {
            match self.events.try_recv() {
                Ok((msg, _)) => {
                    if let Some(n) = notification(msg, self.table) {
                        return Received::Notification(n);
                    }
                }
                Err(TryRecvError::Empty) => return Received::Empty,
                Err(TryRecvError::Closed) => return Received::Closed,
            }
        }
    }

    fn dump(
        &mut self,
        family: Family,
        keep: Keep,
    ) -> impl Future<Output = Result<DumpReport, DumpError>> + Send + 'static {
        let barrier = (family == Family::V4).then(|| self.flushes.barrier());
        let mut handle = self.handle.clone();
        let table = self.table;
        async move {
            if let Some(barrier) = barrier {
                barrier.await?;
            }
            // `request` fails only when the connection task has finished.
            let replies = handle
                .request(dump_request(family))
                .map_err(|_| DumpError::ConnectionLost)?;
            let mut routes = FibSnapshot::new();
            let interrupted = read_dump(replies, &mut routes, table, keep).await?;
            Ok(DumpReport {
                routes,
                interrupted,
            })
        }
    }

    /// Dumps on a connection of its own, opened for this read and closed with
    /// it. The feed's socket cannot take the strict checking that filters the
    /// dump: the full dumps' headers (from `RouteMessageBuilder`) name table
    /// main, protocol static and type unicast, which a strict-checked dump
    /// would apply as filters. And a read abandoned on a socket of its own
    /// leaves no dump running where `__netlink_dump_start` would answer the
    /// feed's next dump with `EBUSY`.
    fn reread(
        &mut self,
        filter: RereadFilter,
        slots: HashSet<RouteSlotV6>,
    ) -> impl Future<Output = Result<Vec<Vec<KernelRouteV6>>, DumpError>> + Send + 'static {
        let request = get_dump(reread_request(filter));
        async move {
            let (mut conn, mut handle, _) =
                rtnetlink::new_connection().map_err(DumpError::Failed)?;
            conn.set_forward_done(true);
            // NETLINK_GET_STRICT_CHK (Linux 4.20+) makes the kernel apply the
            // table and device filters (`ip_valid_fib_dump_req`). Without it
            // the dump is unfiltered: it costs more but gives the same
            // result, because the sets are picked out by slot.
            let _ = conn
                .socket_mut()
                .socket_ref()
                .set_netlink_get_strict_chk(true);
            let _connection = AbortOnDrop(tokio::spawn(conn));
            let replies = handle
                .request(request)
                .map_err(|_| DumpError::ConnectionLost)?;
            let mut sets = Vec::new();
            read_replies(replies, |route| sets.extend(wanted_set(route, &slots))).await?;
            Ok(sets)
        }
    }
}

// ── Re-reading IPv6 sibling sets ──────────────────────────────────────────────
//
// The supervisor decides when a set is re-read (see its module docs); this is
// the request. No request can target one prefix:
// - A strict-checked dump rejects a prefix (`ip_valid_fib_dump_req`:
//   `rtm_dst_len || rtm_src_len || rtm_tos || rtm_scope` is "Invalid values
//   in header for FIB dump request"); it filters only by table, protocol,
//   type and device, and `rt6_dump_route` tests the protocol of the described
//   route alone.
// - `RTM_GETROUTE` with `RTM_F_FIB_MATCH` runs a full policy lookup for an
//   address, and `fib6_select_path` picks the sibling by multipath hash
//   (`match = sibling`), which `rt6_fill_node` then describes. It cannot ask
//   for a given table, metric or sibling.
//
// So the re-read is a dump filtered by table and by the device of the
// inferred route (`fib6_info_uses_dev` matches a set through any sibling),
// and the wanted sets are picked out by slot.

/// The full dump of one family's routes that the snapshot starts from.
fn dump_request(family: Family) -> NetlinkMessage<RouteNetlinkMessage> {
    get_dump(match family {
        Family::V4 => RouteMessageBuilder::<Ipv4Addr>::new().build(),
        Family::V6 => RouteMessageBuilder::<Ipv6Addr>::new().build(),
    })
}

/// `RTM_GETROUTE` with `NLM_F_DUMP`: every route `header` selects.
fn get_dump(header: RouteMessage) -> NetlinkMessage<RouteNetlinkMessage> {
    let mut request = NetlinkMessage::from(RouteNetlinkMessage::GetRoute(header));
    request.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
    request
}

/// An `RTM_GETROUTE` dump request for the IPv6 routes `filter` selects. The
/// header obeys `ip_valid_fib_dump_req`: zero prefix lengths, TOS and scope,
/// and no protocol or type filter.
fn reread_request(filter: RereadFilter) -> RouteMessage {
    let mut msg = RouteMessage::default();
    msg.header.address_family = AddressFamily::Inet6;
    msg.header.table = RouteHeader::RT_TABLE_UNSPEC;
    msg.header.protocol = RouteProtocol::Unspec;
    msg.header.kind = RouteType::Unspec;
    msg.header.scope = RouteScope::Universe;
    msg.attributes
        .push(RouteAttribute::Table(filter.table.get()));
    if let Some(oif) = filter.oif {
        msg.attributes.push(RouteAttribute::Oif(oif.get()));
    }
    msg
}

/// The routes of a dumped message, if it describes a set in one of `slots`.
fn wanted_set(msg: &RouteMessage, slots: &HashSet<RouteSlotV6>) -> Option<Vec<KernelRouteV6>> {
    if msg.header.address_family != AddressFamily::Inet6 {
        return None;
    }
    let set = decode_v6(msg);
    slots.contains(&set.first()?.slot).then_some(set)
}

/// Reads one dump's replies into `into`; returns whether the dump was
/// interrupted (`NLM_F_DUMP_INTR`).
///
/// The dump is complete only when `NLMSG_DONE` arrives: netlink-proto closes
/// a request's reply stream both after `NLMSG_DONE` and when the connection
/// shuts down, so the end of the stream alone proves nothing. A non-zero
/// error in `NLMSG_DONE` (`netlink_dump_done` copies the dumper's error
/// there) or an `NLMSG_ERROR` reply fails the dump. `NLM_F_DUMP_INTR` on any
/// reply, `NLMSG_DONE` included (`netlink_dump_done` calls
/// `nl_dump_check_consistent`), marks it interrupted.
pub(super) async fn read_dump(
    replies: impl Stream<Item = NetlinkMessage<RouteNetlinkMessage>>,
    into: &mut FibSnapshot,
    table: u32,
    keep: Keep,
) -> Result<bool, DumpError> {
    read_replies(replies, |route| {
        if keep == Keep::All || may_be_used(route) {
            apply_dumped(into, route, table);
        }
    })
    .await
}

/// Whether a dumped message can describe a route that a lookup or the list of
/// own addresses uses. One for several IPv6 routes always can: it gives the
/// protocol of the first alone.
fn may_be_used(msg: &RouteMessage) -> bool {
    if msg.header.address_family == AddressFamily::Inet6 && multipath(msg).is_some() {
        return true;
    }
    let kind = u8::from(msg.header.kind);
    kind == RTN_LOCAL || tracked_kind(kind, msg.header.protocol.into()).is_some()
}

/// The routes of a dump that `pick` takes something from.
async fn list_routes<T>(
    replies: impl Stream<Item = NetlinkMessage<RouteNetlinkMessage>>,
    pick: impl Fn(&RouteMessage) -> Option<T>,
) -> io::Result<Vec<T>> {
    let mut out = Vec::new();
    match read_replies(replies, |route| out.extend(pick(route))).await {
        Ok(false) => Ok(out),
        Ok(true) => Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "the routing table changed while it was listed",
        )),
        Err(DumpError::Failed(e)) => Err(e),
        Err(DumpError::ConnectionLost) => Err(connection_lost()),
    }
}

fn connection_lost() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the netlink connection ended before the kernel had listed every route",
    )
}

/// Reads a dump's replies, passing each route to `on_route`, with the
/// completion rules of [`read_dump`].
async fn read_replies(
    replies: impl Stream<Item = NetlinkMessage<RouteNetlinkMessage>>,
    mut on_route: impl FnMut(&RouteMessage),
) -> Result<bool, DumpError> {
    let mut replies = std::pin::pin!(replies);
    let mut interrupted = false;
    while let Some(msg) = replies.next().await {
        interrupted |= msg.header.flags & NLM_F_DUMP_INTR != 0;
        match msg.payload {
            NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewRoute(route)) => {
                on_route(&route);
            }
            NetlinkPayload::Done(done) if done.code < 0 => {
                return Err(DumpError::Failed(io::Error::from_raw_os_error(-done.code)));
            }
            NetlinkPayload::Done(_) => return Ok(interrupted),
            NetlinkPayload::Error(e) if e.code.is_some() => {
                return Err(DumpError::Failed(e.to_io()));
            }
            _ => {}
        }
    }
    Err(DumpError::ConnectionLost)
}

/// Classifies a message from the multicast channel.
///
/// netlink-proto 0.12 turns `ENOBUFS` from `recvmsg` into an `NLMSG_OVERRUN`
/// message (`framed.rs`); route notifications carry `RTM_NEWROUTE` or
/// `RTM_DELROUTE`. Anything else (another address family, a control message)
/// is not a route change for the snapshot.
pub(super) fn notification(
    msg: NetlinkMessage<RouteNetlinkMessage>,
    table: u32,
) -> Option<Notification<NetlinkRouteUpdate>> {
    let flags = msg.header.flags;
    let (route, delete) = match msg.payload {
        NetlinkPayload::Overrun(_) => return Some(Notification::Overrun),
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewRoute(route)) => (route, false),
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::DelRoute(route)) => (route, true),
        _ => return None,
    };
    let family = match route.header.address_family {
        AddressFamily::Inet => Family::V4,
        AddressFamily::Inet6 => Family::V6,
        _ => return None,
    };
    Some(Notification::Route(NetlinkRouteUpdate {
        route,
        flags,
        delete,
        family,
        table,
    }))
}

impl From<FlushNotice> for Notification<NetlinkRouteUpdate> {
    fn from(notice: FlushNotice) -> Self {
        match notice {
            FlushNotice::Flushed => Self::Flushed,
            FlushNotice::Overrun => Self::Overrun,
        }
    }
}

/// A route notification with the netlink header flags it arrived with.
#[derive(Debug)]
pub(super) struct NetlinkRouteUpdate {
    route: RouteMessage,
    flags: u16,
    delete: bool,
    family: Family,
    table: u32,
}

impl RouteUpdate for NetlinkRouteUpdate {
    fn family(&self) -> Family {
        self.family
    }

    /// Returns `true` only when the tracked routes or the host's own addresses
    /// changed (see
    /// [`apply_new`] / [`apply_del`]), so `change_tx` never fires for BGP
    /// routes: they are mirrored only as identities, which keeps every route
    /// we install via `FibWriter` from waking the event loop and triggering a
    /// spurious full `recompute_all` scan over the Loc-RIB.
    ///
    /// The netlink header flags matter: `NLM_F_REPLACE` means the kernel
    /// replaced an existing route without sending `RTM_DELROUTE` for it, and
    /// `NLM_F_APPEND` says where in its slot an IPv4 route was inserted.
    fn apply(&self, snapshot: &mut FibSnapshot) -> bool {
        if self.delete {
            apply_del(snapshot, &self.route, self.table)
        } else {
            apply_new(snapshot, &self.route, self.flags, self.table)
        }
    }

    fn deleted_v6(&self) -> Option<RouteSlotV6> {
        if !self.delete || self.family != Family::V6 || !in_table(&self.route, self.table) {
            return None;
        }
        decode_v6(&self.route).first().map(|r| r.slot)
    }
}

// ── BGP routes in a dump ────────────────────────────────────────────────────────────

/// `(network, prefix_len)` of a dumped route, if it is `RTPROT_BGP` and in
/// `table`.
fn bgp_route_v4(msg: &RouteMessage, table: u32) -> Option<(Ipv4Addr, u8)> {
    if !is_bgp_route(msg) || !in_table(msg, table) {
        return None;
    }
    let network = msg
        .attributes
        .iter()
        .find_map(|a| {
            if let RouteAttribute::Destination(RouteAddress::Inet(v4)) = a {
                Some(*v4)
            } else {
                None
            }
        })
        .unwrap_or(Ipv4Addr::UNSPECIFIED);
    Some((network, msg.header.destination_prefix_length))
}

/// `(network, prefix_len)` of a dumped route, if it is `RTPROT_BGP` and in
/// `table`.
fn bgp_route_v6(msg: &RouteMessage, table: u32) -> Option<(Ipv6Addr, u8)> {
    if !is_bgp_route(msg) || !in_table(msg, table) {
        return None;
    }
    let network = msg
        .attributes
        .iter()
        .find_map(|a| {
            if let RouteAttribute::Destination(RouteAddress::Inet6(v6)) = a {
                Some(*v6)
            } else {
                None
            }
        })
        .unwrap_or(Ipv6Addr::UNSPECIFIED);
    Some((network, msg.header.destination_prefix_length))
}

// ── Route parsing helpers ─────────────────────────────────────────────────────

/// Returns `true` if this route was installed by our own BGP daemon.
///
/// `RTPROT_BGP` (186) is the Linux protocol tag we set on every route written
/// by [`FibWriter`].  These routes must be excluded from [`FibSnapshot`] because:
///
/// 1. **Feedback loop** — if we include them, every `FibWriter` install fires
///    `change_tx`, waking the event loop and triggering a full `recompute_all`
///    scan with no benefit.
///
/// 2. **Semantic correctness** — the oracle answers "is there an IGP/kernel
///    path to this next-hop?"  BGP routes represent *destinations* we are
///    advertising, not the IGP paths we use to *reach* BGP next-hops.
///    Counting a BGP route as evidence of next-hop reachability conflates the
///    two RIBs; recursive next-hop resolution is a distinct, opt-in feature.
fn is_bgp_route(msg: &RouteMessage) -> bool {
    msg.header.protocol == RouteProtocol::Bgp && !is_cached(msg)
}

/// Returns `true` if this is something the kernel cached about one
/// destination, a path MTU or a redirect, rather than a route.
///
/// Without strict checking, a dump lists these exceptions after the route they
/// belong to (`fib_dump_info_fnhe`, `rt6_nh_dump_exceptions`; Linux 5.3+), as
/// host routes with `RTM_F_CLONED`. IPv4 gives them `RTPROT_UNSPEC` even when
/// the route is a BGP one. The kernel notifies neither their creation nor their
/// end, so one that got into the snapshot would outlive its route there.
fn is_cached(msg: &RouteMessage) -> bool {
    msg.header.flags.contains(RouteFlags::Cloned)
}

/// Returns the routing table this message belongs to.
///
/// Linux stores the table ID in `header.table` for IDs ≤ 255. Routes in
/// tables with IDs > 255 carry an `RTA_TABLE` attribute that overrides the
/// header field. We check the attribute first.
fn route_table(msg: &RouteMessage) -> u32 {
    msg.attributes
        .iter()
        .find_map(|a| {
            if let RouteAttribute::Table(t) = a {
                Some(*t)
            } else {
                None
            }
        })
        .unwrap_or_else(|| u32::from(msg.header.table))
}

fn in_table(msg: &RouteMessage, table: u32) -> bool {
    table == 0 || route_table(msg) == table
}

/// The mirrors of `snap` a message belongs to, where the tracked table is
/// `table`: that table's, those of table `local` (for the host's own
/// addresses), or none.
fn mirrors<'a>(
    snap: &'a mut FibSnapshot,
    msg: &RouteMessage,
    table: u32,
) -> Option<(
    &'a mut RouteMirror<KernelRouteV4>,
    &'a mut RouteMirror<KernelRouteV6>,
)> {
    if in_table(msg, table) {
        Some((&mut snap.v4, &mut snap.v6))
    } else if in_table(msg, RT_TABLE_LOCAL) {
        Some((&mut snap.local_v4, &mut snap.local_v6))
    } else {
        None
    }
}

// ── Decoding: netlink message → kernel route identity ─────────────────────────

/// `RTA_NH_ID` in `<linux/rtnetlink.h>`. netlink-packet-route 0.30 has no
/// variant for it, so it arrives as `RouteAttribute::Other`.
const RTA_NH_ID: u16 = 30;

fn destination_v4(msg: &RouteMessage) -> Ipv4Addr {
    // A default route may carry no RTA_DST.
    msg.attributes
        .iter()
        .find_map(|a| match a {
            RouteAttribute::Destination(RouteAddress::Inet(v4)) => Some(*v4),
            _ => None,
        })
        .unwrap_or(Ipv4Addr::UNSPECIFIED)
}

fn destination_v6(msg: &RouteMessage) -> Ipv6Addr {
    msg.attributes
        .iter()
        .find_map(|a| match a {
            RouteAttribute::Destination(RouteAddress::Inet6(v6)) => Some(*v6),
            _ => None,
        })
        .unwrap_or(Ipv6Addr::UNSPECIFIED)
}

fn source_v6(msg: &RouteMessage) -> Ipv6Addr {
    msg.attributes
        .iter()
        .find_map(|a| match a {
            RouteAttribute::Source(RouteAddress::Inet6(v6)) => Some(*v6),
            _ => None,
        })
        .unwrap_or(Ipv6Addr::UNSPECIFIED)
}

fn prefsrc_v4(msg: &RouteMessage) -> Option<Ipv4Addr> {
    msg.attributes.iter().find_map(|a| match a {
        RouteAttribute::PrefSource(RouteAddress::Inet(v4)) => Some(*v4),
        _ => None,
    })
}

fn nexthop_object(msg: &RouteMessage) -> Option<u32> {
    msg.attributes.iter().find_map(|a| match a {
        RouteAttribute::Other(nla) if nla.kind() == RTA_NH_ID && nla.value_len() == 4 => {
            let mut value = [0u8; 4];
            nla.emit_value(&mut value);
            // nla_put_u32 writes host byte order.
            Some(u32::from_ne_bytes(value))
        }
        _ => None,
    })
}

fn multipath(msg: &RouteMessage) -> Option<&[RouteNextHop]> {
    msg.attributes.iter().find_map(|a| match a {
        RouteAttribute::MultiPath(legs) => Some(legs.as_slice()),
        _ => None,
    })
}

/// A gateway (`RTA_GATEWAY`, or `RTA_VIA` for a cross-family gateway) and an
/// output interface, taken from a route's or a multipath leg's attributes.
fn path(attributes: &[RouteAttribute], oif: Option<u32>, onlink: bool) -> NextHopPath {
    let gateway = attributes.iter().find_map(|a| match a {
        RouteAttribute::Gateway(RouteAddress::Inet(v4))
        | RouteAttribute::Via(RouteVia::Inet(v4)) => Some(IpAddr::V4(*v4)),
        RouteAttribute::Gateway(RouteAddress::Inet6(v6))
        | RouteAttribute::Via(RouteVia::Inet6(v6)) => Some(IpAddr::V6(*v6)),
        _ => None,
    });
    let oif = oif.or_else(|| {
        attributes.iter().find_map(|a| match a {
            RouteAttribute::Oif(i) => Some(*i),
            _ => None,
        })
    });
    NextHopPath {
        gateway,
        oif: oif.and_then(NonZeroU32::new),
        onlink,
    }
}

/// `RTNH_F_ONLINK` of a route with a single next hop.
fn onlink(msg: &RouteMessage) -> bool {
    msg.header.flags.contains(RouteFlags::Onlink)
}

/// Decodes an IPv4 route into its kernel identity.
///
/// Returns `None` for a cached exception ([`is_cached`]), and for a table of 0
/// or a destination the kernel would itself reject (`fib_valid_key_len`);
/// neither of those occurs in a kernel-generated message.
fn decode_v4(msg: &RouteMessage) -> Option<KernelRouteV4> {
    if is_cached(msg) {
        return None;
    }
    let slot = RouteSlotV4 {
        table: TableId::new(route_table(msg))?,
        dst: Ipv4Prefix::new(destination_v4(msg), msg.header.destination_prefix_length).ok()?,
        tos: msg.header.tos,
        priority: metric_of(msg),
    };
    let next_hop = if let Some(id) = nexthop_object(msg) {
        NextHopV4::Object(id)
    } else if let Some(legs) = multipath(msg) {
        // One IPv4 alias, several legs: added and deleted as a unit.
        NextHopV4::Multipath(
            legs.iter()
                .map(|leg| MultipathLeg {
                    path: path(
                        &leg.attributes,
                        Some(leg.interface_index),
                        leg.flags.contains(RouteNextHopFlags::Onlink),
                    ),
                    hops: leg.hops,
                })
                .collect(),
        )
    } else {
        NextHopV4::Path(path(&msg.attributes, None, onlink(msg)))
    };
    Some(KernelRouteV4 {
        slot,
        kind: u8::from(msg.header.kind),
        protocol: u8::from(msg.header.protocol),
        scope: u8::from(msg.header.scope),
        prefsrc: prefsrc_v4(msg),
        next_hop,
    })
}

/// Decodes an IPv6 route message into one route per ECMP sibling.
///
/// The kernel stores each IPv6 ECMP sibling as its own `fib6_info` but reports
/// a sibling set as one message with `RTA_MULTIPATH` (`rt6_fill_node`), in
/// notifications and in dumps alike (`fib6_dump_node` dumps a set once). It
/// deletes siblings one at a time, or all at once with one `RTA_MULTIPATH`
/// message. Splitting the message makes these line up. A route using a
/// nexthop object is never split.
///
/// Every returned route carries the header's type and protocol, but only the
/// first one is the route the header describes; see [`apply_new`] for how the
/// others are treated.
///
/// Returns an empty `Vec` for a cached exception ([`is_cached`]), a table of 0
/// or a non-canonical prefix.
fn decode_v6(msg: &RouteMessage) -> Vec<KernelRouteV6> {
    if is_cached(msg) {
        return Vec::new();
    }
    let Some(table) = TableId::new(route_table(msg)) else {
        return Vec::new();
    };
    let Ok(dst) = Ipv6Prefix::new(destination_v6(msg), msg.header.destination_prefix_length) else {
        return Vec::new();
    };
    let Ok(src) = Ipv6Prefix::new(source_v6(msg), msg.header.source_prefix_length) else {
        return Vec::new();
    };
    let slot = RouteSlotV6 {
        table,
        dst,
        src,
        priority: metric_of(msg),
    };
    let protocol = u8::from(msg.header.protocol);
    let kind = u8::from(msg.header.kind);
    // RTA_PREF, like type and protocol, belongs to the route the header
    // describes, and an unreported leg takes it from that sibling the same
    // way its protocol is inferred. Legs created by the same request share it
    // (ip6_route_multipath_add builds every leg from one fib6_config); for a
    // leg of another origin it is a best guess, which only matters when the
    // set competes with another route of its metric.
    let preference = preference_v6(msg);
    let route = |next_hop| KernelRouteV6 {
        slot,
        kind,
        protocol,
        protocol_inferred: false,
        preference,
        next_hop,
    };
    if let Some(id) = nexthop_object(msg) {
        vec![route(NextHopV6::Object(id))]
    } else if let Some(legs) = multipath(msg) {
        legs.iter()
            .map(|leg| {
                route(NextHopV6::Path(path(
                    &leg.attributes,
                    Some(leg.interface_index),
                    leg.flags.contains(RouteNextHopFlags::Onlink),
                )))
            })
            .collect()
    } else {
        vec![route(NextHopV6::Path(path(
            &msg.attributes,
            None,
            onlink(msg),
        )))]
    }
}

/// `RTA_PREF`, normalised as the kernel stores it; absent means medium
/// (`IPV6_EXTRACT_PREF(0)`).
fn preference_v6(msg: &RouteMessage) -> RoutePreference {
    msg.attributes
        .iter()
        .find_map(|a| match a {
            RouteAttribute::Preference(p) => Some(RoutePreference::from_rta_pref(u8::from(*p))),
            _ => None,
        })
        .unwrap_or_default()
}

fn metric_of(msg: &RouteMessage) -> u32 {
    // IPv4 omits RTA_PRIORITY when the priority is 0 (fib_dump_info).
    msg.attributes
        .iter()
        .find_map(|a| {
            if let RouteAttribute::Priority(m) = a {
                Some(*m)
            } else {
                None
            }
        })
        .unwrap_or(0)
}

// ── Snapshot mutation ─────────────────────────────────────────────────────────

/// Adds a route from the initial dump. Dumps list routes in kernel order, so
/// each route goes to the end of its slot.
///
/// An IPv6 dump message describes its first leg only. `fib6_dump_node` never
/// dumps the other siblings separately, so their protocol is inferred from
/// the first (see the `route` module docs) until a message reports it.
fn apply_dumped(snap: &mut FibSnapshot, msg: &RouteMessage, table: u32) -> bool {
    let Some((v4, v6)) = mirrors(snap, msg, table) else {
        return false;
    };
    match msg.header.address_family {
        AddressFamily::Inet => decode_v4(msg).is_some_and(|r| v4.insert(r, Position::Back)),
        AddressFamily::Inet6 => {
            let mut legs = decode_v6(msg).into_iter();
            let Some(first) = legs.next() else {
                return false;
            };
            let mut changed = v6.upsert(first, Position::Back);
            for leg in legs {
                changed |= v6.insert(protocol_inferred(leg), Position::Back);
            }
            changed
        }
        _ => false,
    }
}

/// Applies a `RTM_NEWROUTE` notification whose netlink header carried `flags`.
///
/// Returns `true` if the tracked routes or the host's own addresses changed.
/// Every route is mirrored, so that replacements displace the right one, but
/// other routes (BGP, and types other than unicast, the negative types and
/// `local`) never count as a change.
///
/// - `NLM_F_REPLACE`: the kernel replaced an existing route in place and sent
///   no `RTM_DELROUTE` for it (`fib_table_insert`, `fib6_add_rt2node`).
/// - IPv4 without `NLM_F_REPLACE`: inserted at the end of its slot with
///   `NLM_F_APPEND`, otherwise at the front (`fib_table_insert`).
/// - IPv6 without `NLM_F_REPLACE`: always at the end of its slot
///   (`fib6_add_rt2node`).
///
/// For IPv6 the header describes the first `RTA_MULTIPATH` leg. Without
/// `NLM_F_APPEND`, every leg not yet mirrored comes from the same request
/// (`ip6_route_multipath_add` reports its first new route), so it shares the
/// header's protocol. With `NLM_F_APPEND`, `ip6_route_mpath_notify` reports
/// the set's *first* sibling instead, which may be an older route of another
/// protocol, so new legs get that protocol as an inference. Legs already
/// mirrored keep what is known about them.
///
/// A route that is already mirrored is not added again, so replaying an event
/// that the initial dump already reflected is harmless.
fn apply_new(snap: &mut FibSnapshot, msg: &RouteMessage, flags: u16, table: u32) -> bool {
    let Some((v4, v6)) = mirrors(snap, msg, table) else {
        return false;
    };
    let replace = flags & NLM_F_REPLACE != 0;
    let append = flags & NLM_F_APPEND != 0;
    match msg.header.address_family {
        AddressFamily::Inet => {
            let Some(route) = decode_v4(msg) else {
                return false;
            };
            if replace {
                v4.replace(route)
            } else if append {
                v4.insert(route, Position::Back)
            } else {
                v4.insert(route, Position::Front)
            }
        }
        AddressFamily::Inet6 => {
            let mut legs = decode_v6(msg).into_iter();
            let Some(first) = legs.next() else {
                return false;
            };
            let mut changed = if replace {
                v6.replace(first)
            } else {
                v6.upsert(first, Position::Back)
            };
            for leg in legs {
                let leg = if append { protocol_inferred(leg) } else { leg };
                changed |= v6.insert(leg, Position::Back);
            }
            changed
        }
        _ => false,
    }
}

/// An IPv6 ECMP leg whose message describes another sibling: its protocol is
/// not in the message, so the described sibling's protocol (already on the
/// leg from the header) is marked as an inference.
fn protocol_inferred(mut leg: KernelRouteV6) -> KernelRouteV6 {
    leg.protocol_inferred = true;
    leg
}

/// Applies a `RTM_DELROUTE` notification.
///
/// The kernel reports the identity of the route it removed, so exactly that
/// route is removed here and other routes for the same prefix remain. This
/// applies to BGP routes too: a BGP leg can share an ECMP set with a static one.
/// Returns `true` if the tracked routes or the host's own addresses changed.
fn apply_del(snap: &mut FibSnapshot, msg: &RouteMessage, table: u32) -> bool {
    let Some((v4, v6)) = mirrors(snap, msg, table) else {
        return false;
    };
    match msg.header.address_family {
        AddressFamily::Inet => decode_v4(msg).is_some_and(|r| v4.remove(&r)),
        AddressFamily::Inet6 => decode_v6(msg)
            .iter()
            .fold(false, |changed, r| v6.remove(r) | changed),
        _ => false,
    }
}

// ── Route write helpers ───────────────────────────────────────────────────────

/// The three operations ownership uses, over one netlink connection.
struct NetlinkRoutes {
    handle: rtnetlink::Handle,
}

impl RouteOps for NetlinkRoutes {
    async fn add(&self, route: &OwnedRoute) -> io::Result<()> {
        self.new_route(route, NLM_F_EXCL).await
    }

    async fn append(&self, route: &OwnedRoute) -> io::Result<()> {
        self.new_route(route, NLM_F_APPEND).await
    }

    async fn delete(&self, route: &OwnedRoute) -> io::Result<bool> {
        match self.request(delete_request(route)?).await? {
            Ok(()) => Ok(true),
            // ESRCH: nothing matches every attribute.
            Err(e) if e.code.map(std::num::NonZeroI32::get) == Some(-ESRCH) => Ok(false),
            Err(e) => Err(io::Error::other(rtnetlink::Error::NetlinkError(e))),
        }
    }
}

impl NetlinkRoutes {
    /// Requests every route of `family`.
    fn dump(
        &self,
        family: Family,
    ) -> io::Result<impl Stream<Item = NetlinkMessage<RouteNetlinkMessage>> + use<>> {
        let mut handle = self.handle.clone();
        // This fails only when the connection task has finished.
        handle
            .request(dump_request(family))
            .map_err(|_| connection_lost())
    }

    /// `RTM_NEWROUTE` with `NLM_F_CREATE` and `mode`.
    async fn new_route(&self, route: &OwnedRoute, mode: u16) -> io::Result<()> {
        match self.request(new_route_request(route, mode)?).await? {
            Ok(()) => Ok(()),
            Err(e) if e.code.map(std::num::NonZeroI32::get) == Some(-EEXIST) => {
                Err(io::ErrorKind::AlreadyExists.into())
            }
            Err(e) => Err(io::Error::other(rtnetlink::Error::NetlinkError(e))),
        }
    }

    /// Sends `request` and reads its replies: the outer error is the
    /// connection's, the inner one the kernel's error reply.
    async fn request(
        &self,
        request: NetlinkMessage<RouteNetlinkMessage>,
    ) -> io::Result<Result<(), ErrorMessage>> {
        let mut handle = self.handle.clone();
        let mut replies = handle.request(request).map_err(io::Error::other)?;
        while let Some(reply) = replies.next().await {
            if let NetlinkPayload::Error(e) = reply.payload {
                return Ok(Err(e));
            }
        }
        Ok(Ok(()))
    }
}

/// `RTM_NEWROUTE` for `route`, with `NLM_F_CREATE` and `mode`
/// (`NLM_F_EXCL` or `NLM_F_APPEND`). `rtnetlink`'s builder offers only
/// exclusive creation and replacement.
fn new_route_request(
    route: &OwnedRoute,
    mode: u16,
) -> io::Result<NetlinkMessage<RouteNetlinkMessage>> {
    let mut request = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(route_message(route)?));
    request.header.flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | mode;
    Ok(request)
}

/// `RTM_DELROUTE` for exactly `route`.
fn delete_request(route: &OwnedRoute) -> io::Result<NetlinkMessage<RouteNetlinkMessage>> {
    let mut request = NetlinkMessage::from(RouteNetlinkMessage::DelRoute(route_message(route)?));
    request.header.flags = NLM_F_REQUEST | NLM_F_ACK;
    Ok(request)
}

const ESRCH: i32 = 3;
const EEXIST: i32 = 17;

/// The message naming `route` in full, for adding it or removing exactly it.
///
/// A delete matches the protocol, type, gateway and interface named here, so it
/// leaves any route that differs in one of them.
fn route_message(route: &OwnedRoute) -> io::Result<RouteMessage> {
    let mut message = match route.destination {
        IpAddr::V4(dst) => {
            let mut builder = RouteMessageBuilder::<Ipv4Addr>::new()
                .destination_prefix(dst, route.prefix_len)
                .table_id(route.table)
                .priority(route.metric)
                .protocol(RouteProtocol::Bgp);
            if let Forwarding::Via(next_hop) = route.forwarding {
                builder = match next_hop.gateway {
                    IpAddr::V4(gateway) => builder.gateway(gateway),
                    IpAddr::V6(gateway) => builder.via(gateway),
                };
                if let Some(interface) = next_hop.interface {
                    builder = builder.output_interface(interface.get());
                }
                if next_hop.onlink {
                    builder = builder.onlink();
                }
            }
            builder.build()
        }
        IpAddr::V6(dst) => {
            let mut builder = RouteMessageBuilder::<Ipv6Addr>::new()
                .destination_prefix(dst, route.prefix_len)
                .table_id(route.table)
                .priority(route.metric)
                .protocol(RouteProtocol::Bgp);
            if let Forwarding::Via(next_hop) = route.forwarding {
                let IpAddr::V6(gateway) = next_hop.gateway else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "an IPv6 route cannot have an IPv4 gateway",
                    ));
                };
                builder = builder.gateway(gateway);
                if let Some(interface) = next_hop.interface {
                    builder = builder.output_interface(interface.get());
                }
                if next_hop.onlink {
                    builder = builder.onlink();
                }
            }
            builder.build()
        }
    };
    if route.forwarding == Forwarding::Blackhole {
        message.header.kind = RouteType::BlackHole;
    }
    Ok(message)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "linux_error_path_tests.rs"]
mod error_path_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use netlink_packet_route::{
        AddressFamily,
        route::{
            RouteAddress, RouteAttribute, RouteHeader, RouteMessage, RouteProtocol, RouteType,
        },
    };

    use super::*;
    use crate::fib::{RejectKind, RouteKind, supervisor};

    // ── helpers ───────────────────────────────────────────────────────────────

    fn igp_v4_msg(network: &str, prefix_len: u8, metric: u32, table: u32) -> RouteMessage {
        let mut msg = RouteMessage::default();
        msg.header.address_family = AddressFamily::Inet;
        msg.header.kind = RouteType::Unicast;
        msg.header.protocol = RouteProtocol::Ospf;
        msg.header.destination_prefix_length = prefix_len;
        msg.header.table = u8::try_from(table).unwrap_or(RouteHeader::RT_TABLE_MAIN);
        msg.attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet(
                network.parse().unwrap(),
            )));
        msg.attributes.push(RouteAttribute::Priority(metric));
        msg
    }

    fn bgp_v4_msg(network: &str, prefix_len: u8, table: u32) -> RouteMessage {
        let mut msg = igp_v4_msg(network, prefix_len, 20, table);
        msg.header.protocol = RouteProtocol::Bgp;
        msg
    }

    fn igp_v6_msg(network: &str, prefix_len: u8, metric: u32, table: u32) -> RouteMessage {
        let mut msg = RouteMessage::default();
        msg.header.address_family = AddressFamily::Inet6;
        msg.header.kind = RouteType::Unicast;
        msg.header.protocol = RouteProtocol::Ospf;
        msg.header.destination_prefix_length = prefix_len;
        msg.header.table = u8::try_from(table).unwrap_or(RouteHeader::RT_TABLE_MAIN);
        msg.attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet6(
                network.parse().unwrap(),
            )));
        msg.attributes.push(RouteAttribute::Priority(metric));
        msg
    }

    fn bgp_v6_msg(network: &str, prefix_len: u8, table: u32) -> RouteMessage {
        let mut msg = igp_v6_msg(network, prefix_len, 20, table);
        msg.header.protocol = RouteProtocol::Bgp;
        msg
    }

    // ── is_bgp_route ─────────────────────────────────────────────────────────

    #[test]
    fn bgp_route_identified_correctly() {
        assert!(is_bgp_route(&bgp_v4_msg("10.0.0.0", 8, 254)));
    }

    #[test]
    fn ospf_route_not_identified_as_bgp() {
        assert!(!is_bgp_route(&igp_v4_msg("10.0.0.0", 8, 100, 254)));
    }

    // ── Request wire format ─────────────────────────────────────────────────
    //
    // These tests serialize the requests the production builders make and
    // read the bytes with the layouts and values of the kernel UAPI headers,
    // not with netlink-packet-route, so a builder (or a library default)
    // that changes what reaches the kernel fails here.
    //
    // <linux/netlink.h>: struct nlmsghdr { __u32 nlmsg_len; __u16 nlmsg_type;
    //   __u16 nlmsg_flags; __u32 nlmsg_seq; __u32 nlmsg_pid; } (16 bytes);
    //   NLM_F_REQUEST 0x01, NLM_F_ACK 0x04, NLM_F_EXCL 0x200,
    //   NLM_F_CREATE 0x400, NLM_F_APPEND 0x800, NLM_F_DUMP 0x300.
    // <linux/rtnetlink.h>: RTM_NEWROUTE 24, RTM_DELROUTE 25, RTM_GETROUTE 26;
    //   struct rtmsg { rtm_family, rtm_dst_len, rtm_src_len, rtm_tos,
    //   rtm_table, rtm_protocol, rtm_scope, rtm_type (one byte each);
    //   unsigned rtm_flags; } (12 bytes); struct rtattr { unsigned short
    //   rta_len; unsigned short rta_type; } padded to 4 bytes (RTA_ALIGN);
    //   RTA_DST 1, RTA_OIF 4, RTA_GATEWAY 5, RTA_PRIORITY 6, RTA_TABLE 15,
    //   RTA_VIA 18 (struct rtvia { __kernel_sa_family_t rtvia_family;
    //   __u8 rtvia_addr[]; }); RTN_UNICAST 1, RTN_BLACKHOLE 6; RTPROT_BGP
    //   186; RT_SCOPE_UNIVERSE 0; RT_TABLE_MAIN 254; RTNH_F_ONLINK 4.
    // Netlink is in host byte order.

    const RTM_NEWROUTE: u16 = 24;
    const RTM_DELROUTE: u16 = 25;
    const RTM_GETROUTE: u16 = 26;
    const F_REQUEST: u16 = 0x01;
    const F_ACK: u16 = 0x04;
    const F_EXCL: u16 = 0x200;
    const F_CREATE: u16 = 0x400;
    const F_APPEND: u16 = 0x800;
    const F_DUMP: u16 = 0x300;
    const RTA_DST: u16 = 1;
    const RTA_OIF: u16 = 4;
    const RTA_GATEWAY: u16 = 5;
    const RTA_PRIORITY: u16 = 6;
    const RTA_TABLE: u16 = 15;
    const RTA_VIA: u16 = 18;
    const RTN_UNICAST: u8 = 1;
    const RTN_BLACKHOLE: u8 = 6;
    const RTPROT_BGP: u8 = 186;
    const RTNH_F_ONLINK: u32 = 4;
    // <linux/socket.h> (via libc, which does not use netlink-packet-route).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    const AF_INET: u8 = libc::AF_INET as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    const AF_INET6: u8 = libc::AF_INET6 as u8;

    /// A request as the kernel reads it.
    #[derive(Debug)]
    struct Wire {
        kind: u16,
        flags: u16,
        /// `struct rtmsg`'s eight one-byte fields, in order.
        rtm: [u8; 8],
        rtm_flags: u32,
        /// `(rta_type, payload)`, sorted by type.
        attributes: Vec<(u16, Vec<u8>)>,
    }

    impl Wire {
        /// The table the kernel uses: `RTA_TABLE` if present, else
        /// `rtm_table` (`rtm_to_fib_config` in `net/ipv4/fib_frontend.c`,
        /// `rtm_to_fib6_config` in `net/ipv6/route.c`).
        fn table(&self) -> u32 {
            self.attributes
                .iter()
                .find(|(kind, _)| *kind == RTA_TABLE)
                .map_or(u32::from(self.rtm[4]), |(_, v)| {
                    u32::from_ne_bytes(v[..].try_into().unwrap())
                })
        }

        fn attribute_types(&self) -> Vec<u16> {
            self.attributes.iter().map(|(kind, _)| *kind).collect()
        }

        fn attribute(&self, kind: u16) -> Option<&[u8]> {
            self.attributes
                .iter()
                .find(|(k, _)| *k == kind)
                .map(|(_, v)| &v[..])
        }
    }

    fn wire(mut message: NetlinkMessage<RouteNetlinkMessage>) -> Wire {
        message.finalize();
        let mut bytes = vec![0; message.buffer_len()];
        message.serialize(&mut bytes);
        let u16_at = |at: usize| u16::from_ne_bytes([bytes[at], bytes[at + 1]]);
        let len = u32::from_ne_bytes(bytes[0..4].try_into().unwrap());
        assert_eq!(len as usize, bytes.len(), "nlmsg_len");
        let mut attributes = Vec::new();
        let mut at = 16 + 12;
        while at < bytes.len() {
            let rta_len = usize::from(u16_at(at));
            assert!(rta_len >= 4 && at + rta_len <= bytes.len(), "rta_len");
            attributes.push((u16_at(at + 2), bytes[at + 4..at + rta_len].to_vec()));
            at += rta_len.next_multiple_of(4);
        }
        attributes.sort();
        Wire {
            kind: u16_at(4),
            flags: u16_at(6),
            rtm: bytes[16..24].try_into().unwrap(),
            rtm_flags: u32::from_ne_bytes(bytes[24..28].try_into().unwrap()),
            attributes,
        }
    }

    fn owned(destination: &str, forwarding: Forwarding) -> OwnedRoute {
        let destination: IpAddr = destination.parse().unwrap();
        OwnedRoute {
            destination,
            prefix_len: 24,
            table: 254,
            metric: 20,
            forwarding,
        }
    }

    fn via(gateway: &str, interface: u32, onlink: bool) -> Forwarding {
        Forwarding::Via(ImmediateNextHop {
            gateway: gateway.parse().unwrap(),
            interface: crate::fib::InterfaceIndex::new(interface),
            onlink,
        })
    }

    /// An add is `RTM_NEWROUTE` with `NLM_F_CREATE | NLM_F_EXCL` (fails if
    /// the slot holds anything: owned.rs), and an append replaces
    /// `NLM_F_EXCL` with `NLM_F_APPEND`. Both ask for an acknowledgement, so
    /// a failure is reported.
    #[test]
    fn route_adds_and_appends_carry_their_netlink_flags() {
        let route = owned("192.0.2.0", via("10.0.0.1", 3, false));
        let add = wire(new_route_request(&route, NLM_F_EXCL).unwrap());
        assert_eq!(add.kind, RTM_NEWROUTE);
        assert_eq!(add.flags, F_REQUEST | F_ACK | F_CREATE | F_EXCL);
        let append = wire(new_route_request(&route, NLM_F_APPEND).unwrap());
        assert_eq!(append.kind, RTM_NEWROUTE);
        assert_eq!(append.flags, F_REQUEST | F_ACK | F_CREATE | F_APPEND);
    }

    /// An IPv4 route through an IPv4 gateway names, besides its prefix,
    /// everything a delete matches on (`fib_table_delete` in
    /// `net/ipv4/fib_trie.c`: type, scope, protocol, priority and the next hop
    /// through `fib_nh_match`), and nothing else.
    #[test]
    fn an_ipv4_route_request_names_the_route_in_full() {
        let request = wire(
            new_route_request(&owned("192.0.2.0", via("10.0.0.1", 3, false)), NLM_F_EXCL).unwrap(),
        );
        // family, dst_len, src_len, tos, table, protocol, scope, type
        assert_eq!(
            request.rtm,
            [AF_INET, 24, 0, 0, 254, RTPROT_BGP, 0, RTN_UNICAST]
        );
        assert_eq!(request.rtm_flags, 0);
        assert_eq!(request.table(), 254);
        assert_eq!(
            request.attributes,
            [
                (RTA_DST, vec![192, 0, 2, 0]),
                (RTA_OIF, 3u32.to_ne_bytes().to_vec()),
                (RTA_GATEWAY, vec![10, 0, 0, 1]),
                (RTA_PRIORITY, 20u32.to_ne_bytes().to_vec()),
            ]
        );
    }

    /// The IPv6 route of the same shape, here in a table above 255, which
    /// only `RTA_TABLE` can name, and on-link (`RTNH_F_ONLINK` in
    /// `rtm_flags`, which `rtm_to_fib6_config` copies into `fc_flags`).
    #[test]
    fn an_ipv6_route_request_names_the_route_in_full() {
        let route = OwnedRoute {
            table: 1000,
            metric: 7,
            prefix_len: 48,
            ..owned("2001:db8::", via("fe80::1", 9, true))
        };
        let request = wire(new_route_request(&route, NLM_F_EXCL).unwrap());
        assert_eq!(request.rtm[..4], [AF_INET6, 48, 0, 0]);
        assert_eq!(request.rtm[5..], [RTPROT_BGP, 0, RTN_UNICAST]);
        assert_eq!(request.rtm_flags, RTNH_F_ONLINK);
        assert_eq!(request.table(), 1000);
        let fe80_1: Ipv6Addr = "fe80::1".parse().unwrap();
        let db8: Ipv6Addr = "2001:db8::".parse().unwrap();
        assert_eq!(
            request.attributes,
            [
                (RTA_DST, db8.octets().to_vec()),
                (RTA_OIF, 9u32.to_ne_bytes().to_vec()),
                (RTA_GATEWAY, fe80_1.octets().to_vec()),
                (RTA_PRIORITY, 7u32.to_ne_bytes().to_vec()),
                (RTA_TABLE, 1000u32.to_ne_bytes().to_vec()),
            ]
        );
    }

    /// RFC 5549 next hop: an IPv4 route through an IPv6 gateway uses
    /// `RTA_VIA` (`struct rtvia`: family, then the address), not
    /// `RTA_GATEWAY`, which for an IPv4 route holds an IPv4 address
    /// (`rtm_to_fib_config` rejects both together).
    #[test]
    fn an_ipv4_route_through_an_ipv6_gateway_uses_rta_via() {
        let request = wire(
            new_route_request(&owned("192.0.2.0", via("fe80::1", 3, false)), NLM_F_EXCL).unwrap(),
        );
        assert_eq!(request.rtm[0], AF_INET);
        assert_eq!(request.attribute(RTA_GATEWAY), None);
        let mut rtvia = u16::from(AF_INET6).to_ne_bytes().to_vec();
        rtvia.extend("fe80::1".parse::<Ipv6Addr>().unwrap().octets());
        assert_eq!(request.attribute(RTA_VIA), Some(&rtvia[..]));
    }

    /// A null route is `RTN_BLACKHOLE` with no next hop, still tagged
    /// `RTPROT_BGP` at the writer's metric.
    #[test]
    fn a_null_route_request_is_a_blackhole_without_a_next_hop() {
        for (destination, family, dst) in [
            ("192.0.2.0", AF_INET, vec![192, 0, 2, 0]),
            (
                "2001:db8::",
                AF_INET6,
                "2001:db8::".parse::<Ipv6Addr>().unwrap().octets().to_vec(),
            ),
        ] {
            let route = owned(destination, Forwarding::Blackhole);
            let request = wire(new_route_request(&route, NLM_F_EXCL).unwrap());
            assert_eq!(
                request.rtm,
                [family, 24, 0, 0, 254, RTPROT_BGP, 0, RTN_BLACKHOLE]
            );
            assert_eq!(
                request.attributes,
                [(RTA_DST, dst), (RTA_PRIORITY, 20u32.to_ne_bytes().to_vec())]
            );
        }
    }

    /// A delete is `RTM_DELROUTE` with an acknowledgement and no other
    /// flag, and names the route exactly as its add did, so it matches only
    /// that route (`fib_table_delete`; `ip6_route_del` in
    /// `net/ipv6/route.c`).
    #[test]
    fn a_delete_request_names_exactly_what_the_add_named() {
        for route in [
            owned("192.0.2.0", via("10.0.0.1", 3, true)),
            owned("192.0.2.0", via("fe80::1", 3, false)),
            owned("2001:db8::", via("fe80::1", 4, false)),
            OwnedRoute {
                table: 1000,
                ..owned("192.0.2.0", Forwarding::Blackhole)
            },
        ] {
            let add = wire(new_route_request(&route, NLM_F_EXCL).unwrap());
            let delete = wire(delete_request(&route).unwrap());
            assert_eq!(delete.kind, RTM_DELROUTE);
            assert_eq!(delete.flags, F_REQUEST | F_ACK, "{route:?}");
            assert_eq!(
                (delete.rtm, delete.rtm_flags, &delete.attributes),
                (add.rtm, add.rtm_flags, &add.attributes),
                "{route:?}"
            );
            assert_eq!(delete.table(), route.table);
        }
    }

    /// An IPv6 route with an IPv4 gateway is refused before any request.
    #[test]
    fn an_ipv6_route_with_an_ipv4_gateway_is_not_sent() {
        let route = owned("2001:db8::", via("10.0.0.1", 3, false));
        let error = new_route_request(&route, NLM_F_EXCL).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(delete_request(&route).is_err());
    }

    /// The snapshot's full dumps are `RTM_GETROUTE` with `NLM_F_DUMP` for
    /// one family, and do not set `RTM_F_CLONED`, which would ask for the
    /// route cache instead of the FIB (`inet_dump_fib`).
    #[test]
    fn full_dump_requests_ask_for_every_route_of_their_family() {
        for (family, expected) in [(Family::V4, AF_INET), (Family::V6, AF_INET6)] {
            let request = wire(dump_request(family));
            assert_eq!(request.kind, RTM_GETROUTE);
            assert_eq!(request.flags, F_REQUEST | F_DUMP);
            assert_eq!(request.rtm[0], expected);
            assert_eq!(request.rtm_flags, 0);
        }
    }

    /// The re-read is a dump (see `reread_request_obeys_the_strict_dump_rules`
    /// for its header) with only the table and device filters.
    #[test]
    fn the_reread_request_is_a_filtered_ipv6_dump() {
        let request = wire(get_dump(reread_request(RereadFilter {
            table: TableId::new(300).unwrap(),
            oif: NonZeroU32::new(7),
        })));
        assert_eq!(request.kind, RTM_GETROUTE);
        assert_eq!(request.flags, F_REQUEST | F_DUMP);
        assert_eq!(request.rtm, [AF_INET6, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(request.attribute_types(), [RTA_OIF, RTA_TABLE]);
        assert_eq!(request.table(), 300);
        assert_eq!(request.attribute(RTA_OIF), Some(&7u32.to_ne_bytes()[..]));
    }

    // ── Fixtures for the identity tests ──────────────────────────────────────
    //
    // Notification flags as the kernel sets them on the RTM_NEWROUTE it
    // multicasts (fib_table_insert / fib6_add_rt2node):
    // - a new route in an empty slot: NLM_F_EXCL | NLM_F_CREATE;
    // - `ip route append` into an occupied IPv4 slot: NLM_F_CREATE | NLM_F_APPEND;
    // - `ip route replace` of an existing route: NLM_F_REPLACE.
    const CREATE: u16 = netlink_packet_core::NLM_F_EXCL | netlink_packet_core::NLM_F_CREATE;
    const APPEND: u16 = netlink_packet_core::NLM_F_CREATE | NLM_F_APPEND;
    const REPLACE: u16 = NLM_F_REPLACE;

    fn with_gateway(mut msg: RouteMessage, gateway: &str) -> RouteMessage {
        let addr = match gateway.parse::<IpAddr>().unwrap() {
            IpAddr::V4(v4) => RouteAddress::Inet(v4),
            IpAddr::V6(v6) => RouteAddress::Inet6(v6),
        };
        msg.attributes.push(RouteAttribute::Gateway(addr));
        msg
    }

    fn with_oif(mut msg: RouteMessage, oif: u32) -> RouteMessage {
        msg.attributes.push(RouteAttribute::Oif(oif));
        msg
    }

    /// An IPv6 message for an ECMP sibling set, as `rt6_fill_node` encodes it.
    fn ecmp_v6_msg(
        network: &str,
        prefix_len: u8,
        metric: u32,
        legs: &[(&str, u32)],
    ) -> RouteMessage {
        let mut msg = igp_v6_msg(network, prefix_len, metric, 254);
        let legs = legs
            .iter()
            .map(|&(gw, oif)| {
                let mut leg = RouteNextHop::default();
                leg.interface_index = oif;
                leg.attributes
                    .push(RouteAttribute::Gateway(RouteAddress::Inet6(
                        gw.parse().unwrap(),
                    )));
                leg
            })
            .collect();
        msg.attributes.push(RouteAttribute::MultiPath(legs));
        msg
    }

    /// The negative route types, in `ip-route(8)` order.
    const NEGATIVE_TYPES: [RouteType; 4] = [
        RouteType::BlackHole,
        RouteType::Unreachable,
        RouteType::Prohibit,
        RouteType::Throw,
    ];

    /// A negative IPv4 route as the kernel reports it: `ip route add
    /// blackhole ...` uses `RTPROT_BOOT` and universe scope, and the kernel
    /// refuses a gateway or device for these types (`fib_create_info`).
    fn negative_v4_msg(
        network: &str,
        prefix_len: u8,
        metric: u32,
        kind: RouteType,
    ) -> RouteMessage {
        let mut msg = igp_v4_msg(network, prefix_len, metric, 254);
        msg.header.kind = kind;
        msg.header.protocol = RouteProtocol::Boot;
        msg
    }

    /// A negative IPv6 route as the kernel reports it: on the loopback device
    /// (`fib6_nh_init` holds `net->loopback_dev`), which is ifindex 1.
    fn negative_v6_msg(
        network: &str,
        prefix_len: u8,
        metric: u32,
        kind: RouteType,
    ) -> RouteMessage {
        let mut msg = with_oif(igp_v6_msg(network, prefix_len, metric, 254), 1);
        msg.header.kind = kind;
        msg.header.protocol = RouteProtocol::Boot;
        msg
    }

    fn metric_v4(snap: &FibSnapshot, addr: &str) -> Option<u32> {
        snap.igp_metric_v4(addr.parse().unwrap())
    }

    fn metric_v6(snap: &FibSnapshot, addr: &str) -> Option<u32> {
        snap.igp_metric_v6(addr.parse().unwrap())
    }

    // ── Tracking policy ──────────────────────────────────────────────────────

    #[test]
    fn unicast_and_negative_routes_are_tracked_bgp_and_local_types_are_not() {
        assert!(
            !decode_v4(&bgp_v4_msg("10.0.0.0", 8, 254))
                .unwrap()
                .is_tracked()
        );
        assert!(!decode_v6(&bgp_v6_msg("2001:db8::", 32, 254))[0].is_tracked());
        assert!(
            decode_v4(&igp_v4_msg("10.0.0.0", 8, 100, 254))
                .unwrap()
                .is_tracked()
        );
        // Issue #57: a negative route decides reachability for what it covers.
        for kind in NEGATIVE_TYPES {
            let v4 = negative_v4_msg("10.0.0.0", 8, 100, kind);
            assert!(decode_v4(&v4).unwrap().is_tracked(), "{kind:?}");
            let v6 = negative_v6_msg("2001:db8::", 32, 100, kind);
            assert!(decode_v6(&v6)[0].is_tracked(), "{kind:?}");
            // FibWriter's own RFC 7999 blackholes stay excluded like every
            // other BGP route.
            let mut bgp = v4;
            bgp.header.protocol = RouteProtocol::Bgp;
            assert!(!decode_v4(&bgp).unwrap().is_tracked(), "BGP {kind:?}");
        }
        for kind in [
            RouteType::Local,
            RouteType::Broadcast,
            RouteType::Anycast,
            RouteType::Multicast,
            RouteType::Nat,
            RouteType::Unspec,
        ] {
            let mut msg = igp_v4_msg("10.0.0.0", 8, 100, 254);
            msg.header.kind = kind;
            assert!(!decode_v4(&msg).unwrap().is_tracked(), "{kind:?}");
            let mut snap = FibSnapshot::new();
            // A route to the host itself is reported, as an address of its
            // own, and still resolves nothing.
            let changed = apply_new(&mut snap, &msg, CREATE, 254);
            assert_eq!(changed, kind == RouteType::Local, "{kind:?}");
            assert!(!snap.is_v4_reachable("10.0.0.1".parse().unwrap()));
        }
    }

    #[test]
    fn apply_new_bgp_route_returns_false_and_leaves_snapshot_empty() {
        let mut snap = FibSnapshot::new();
        assert!(!apply_new(
            &mut snap,
            &bgp_v4_msg("10.0.0.0", 8, 254),
            CREATE,
            254
        ));
        assert!(!apply_new(
            &mut snap,
            &bgp_v6_msg("2001:db8::", 32, 254),
            CREATE,
            254
        ));
        // Mirrored for slot bookkeeping, but never used or reported.
        assert_eq!(snap.routes_v4().count() + snap.routes_v6().count(), 0);
        assert_eq!(snap.igp_metric_v4("10.1.1.1".parse().unwrap()), None);
        assert_eq!(snap.igp_metric_v6("2001:db8::1".parse().unwrap()), None);
    }

    #[test]
    fn apply_new_rejects_route_in_wrong_table() {
        let mut snap = FibSnapshot::new();
        assert!(!apply_new(
            &mut snap,
            &igp_v4_msg("10.0.0.0", 8, 100, 200),
            CREATE,
            254
        ));
        assert!(!apply_new(
            &mut snap,
            &igp_v6_msg("2001:db8::", 32, 100, 200),
            CREATE,
            254
        ));
        assert!(snap.v4.is_empty() && snap.v6.is_empty());
    }

    #[test]
    fn apply_del_bgp_route_returns_false() {
        let mut snap = FibSnapshot::new();
        apply_new(&mut snap, &igp_v4_msg("10.0.0.0", 8, 20, 254), CREATE, 254);
        let mut del = igp_v4_msg("10.0.0.0", 8, 20, 254);
        del.header.protocol = RouteProtocol::Bgp;
        assert!(
            !apply_del(&mut snap, &del, 254),
            "BGP DelRoute must not signal change"
        );
        assert_eq!(snap.v4.len(), 1);
    }

    // ── Decoding ─────────────────────────────────────────────────────────────

    #[test]
    fn decode_v4_reads_every_identity_field() {
        let mut msg = with_oif(
            with_gateway(igp_v4_msg("10.1.0.0", 16, 30, 254), "192.0.2.1"),
            7,
        );
        msg.header.tos = 0x10;
        msg.attributes
            .push(RouteAttribute::PrefSource(RouteAddress::Inet(
                "192.0.2.9".parse().unwrap(),
            )));
        let r = decode_v4(&msg).unwrap();
        assert_eq!(r.kind, u8::from(RouteType::Unicast));
        assert_eq!(r.slot.table, TableId::MAIN);
        assert_eq!(r.slot.dst.to_string(), "10.1.0.0/16");
        assert_eq!(r.slot.tos, 0x10);
        assert_eq!(r.slot.priority, 30);
        assert_eq!(r.protocol, u8::from(RouteProtocol::Ospf));
        assert_eq!(r.prefsrc, Some("192.0.2.9".parse().unwrap()));
        assert_eq!(
            r.next_hop,
            NextHopV4::Path(NextHopPath {
                gateway: Some("192.0.2.1".parse().unwrap()),
                oif: NonZeroU32::new(7),
                onlink: false
            })
        );
    }

    #[test]
    fn decode_v4_default_route_without_destination_is_zero_prefix() {
        // fib_dump_info omits RTA_DST when the prefix length is 0.
        let mut msg = RouteMessage::default();
        msg.header.address_family = AddressFamily::Inet;
        msg.header.kind = RouteType::Unicast;
        msg.header.table = 254;
        let r = decode_v4(&msg).unwrap();
        assert_eq!(r.slot.dst, Ipv4Prefix::DEFAULT);
        assert_eq!(r.slot.priority, 0, "absent RTA_PRIORITY means priority 0");
    }

    #[test]
    fn decode_rejects_unspecified_table_and_host_bits() {
        let mut msg = igp_v4_msg("10.0.0.0", 8, 1, 254);
        msg.header.table = 0;
        assert!(
            decode_v4(&msg).is_none(),
            "RT_TABLE_UNSPEC is not a real table"
        );
        // fib_valid_key_len: "Invalid prefix for given prefix length".
        assert!(decode_v4(&igp_v4_msg("10.0.0.1", 8, 1, 254)).is_none());
        assert_eq!(
            decode_v6(&igp_v6_msg("2001:db8::1", 32, 1, 254)),
            Vec::new()
        );
    }

    #[test]
    fn route_table_uses_rta_table_attribute_when_present() {
        let mut msg = igp_v4_msg("10.0.0.0", 8, 100, 254);
        // Table IDs > 255 are stored in RTA_TABLE, not the header byte.
        msg.attributes.push(RouteAttribute::Table(300));
        assert_eq!(route_table(&msg), 300);
        assert_eq!(decode_v4(&msg).unwrap().slot.table.get(), 300);
    }

    #[test]
    fn route_table_falls_back_to_header_when_no_attribute() {
        let msg = igp_v4_msg("10.0.0.0", 8, 100, 254);
        assert_eq!(route_table(&msg), 254);
    }

    #[test]
    fn in_table_zero_matches_any_table() {
        let msg = igp_v4_msg("10.0.0.0", 8, 100, 200);
        assert!(
            in_table(&msg, 0),
            "table 0 must match routes from any table"
        );
    }

    #[test]
    fn decode_reads_nexthop_object_id() {
        // RTA_NH_ID is a host-order u32 (nla_put_u32 in rt6_fill_node /
        // fib_dump_info).
        let nh = RouteAttribute::Other(netlink_packet_core::DefaultNla::new(
            RTA_NH_ID,
            42u32.to_ne_bytes().to_vec(),
        ));
        let mut v4 = igp_v4_msg("10.0.0.0", 8, 1, 254);
        v4.attributes.push(nh.clone());
        assert_eq!(decode_v4(&v4).unwrap().next_hop, NextHopV4::Object(42));

        // Even if compat mode adds RTA_MULTIPATH, a nexthop-object route is one
        // route and is not split.
        let mut v6 = ecmp_v6_msg("2001:db8::", 32, 1, &[("fe80::1", 2), ("fe80::2", 3)]);
        v6.attributes.push(nh);
        let routes = decode_v6(&v6);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].next_hop, NextHopV6::Object(42));
    }

    #[test]
    fn decode_v4_keeps_multipath_legs_together() {
        // An IPv4 multipath route is one fib_alias; it must stay one route.
        let mut msg = igp_v4_msg("10.0.0.0", 8, 1, 254);
        let legs = ["192.0.2.1", "192.0.2.2"]
            .iter()
            .zip([2u32, 3])
            .map(|(gw, oif)| {
                let mut leg = RouteNextHop::default();
                leg.interface_index = oif;
                leg.hops = 1;
                leg.attributes
                    .push(RouteAttribute::Gateway(RouteAddress::Inet(
                        gw.parse().unwrap(),
                    )));
                leg
            })
            .collect();
        msg.attributes.push(RouteAttribute::MultiPath(legs));
        let NextHopV4::Multipath(legs) = decode_v4(&msg).unwrap().next_hop else {
            panic!("expected multipath");
        };
        assert_eq!(legs.len(), 2);
        assert_eq!(legs[1].path.oif, NonZeroU32::new(3));
        assert_eq!(legs[1].hops, 1);
    }

    #[test]
    fn decode_v6_splits_ecmp_siblings_and_reads_source_prefix() {
        let msg = ecmp_v6_msg("2001:db8::", 32, 5, &[("fe80::1", 2), ("fe80::2", 3)]);
        let routes = decode_v6(&msg);
        assert_eq!(routes.len(), 2);
        assert!(
            routes
                .iter()
                .all(|r| r.slot.priority == 5 && r.qualifies_for_ecmp())
        );

        let mut sourced = igp_v6_msg("2001:db8::", 32, 5, 254);
        sourced.header.source_prefix_length = 48;
        sourced
            .attributes
            .push(RouteAttribute::Source(RouteAddress::Inet6(
                "2001:db8:1::".parse().unwrap(),
            )));
        assert_eq!(
            decode_v6(&sourced)[0].slot.src.to_string(),
            "2001:db8:1::/48"
        );
    }

    // ── Issue #56 acceptance: same prefix, metrics 10 and 100 ────────────────
    //
    // fib_table_insert groups IPv4 aliases by "[prefix,dscp,priority]" and
    // fib6_add_rt2node groups IPv6 routes by metric, so two routes for one
    // prefix with different priorities are two kernel routes. The lookup takes
    // the lowest priority (fib_table_lookup walks aliases in ascending
    // priority; fib6 nodes are sorted by metric). fib_table_delete and
    // fib6_del remove exactly one route and report it in RTM_DELROUTE.

    fn same_prefix_lifecycle(
        primary: &RouteMessage,
        backup: &RouteMessage,
        metric: impl Fn(&FibSnapshot) -> Option<u32>,
    ) {
        for (first, second) in [(primary, backup), (backup, primary)] {
            let mut snap = FibSnapshot::new();
            assert!(apply_new(&mut snap, first, CREATE, 254));
            assert!(
                apply_new(&mut snap, second, CREATE, 254),
                "a second priority for the same prefix is a new route"
            );
            assert_eq!(
                metric(&snap),
                Some(10),
                "lowest priority wins in either order"
            );

            let mut backup_gone = snap.clone();
            assert!(apply_del(&mut backup_gone, backup, 254));
            assert_eq!(
                metric(&backup_gone),
                Some(10),
                "deleting the backup keeps the primary"
            );

            let mut primary_gone = snap.clone();
            assert!(apply_del(&mut primary_gone, primary, 254));
            assert_eq!(
                metric(&primary_gone),
                Some(100),
                "deleting the primary falls back"
            );

            assert!(apply_del(&mut primary_gone, backup, 254));
            assert_eq!(metric(&primary_gone), None);
        }
    }

    #[test]
    fn ipv4_same_prefix_different_metrics_are_distinct_routes() {
        same_prefix_lifecycle(
            &igp_v4_msg("198.51.100.0", 24, 10, 254),
            &igp_v4_msg("198.51.100.0", 24, 100, 254),
            |s| metric_v4(s, "198.51.100.7"),
        );
    }

    #[test]
    fn ipv6_same_prefix_different_metrics_are_distinct_routes() {
        same_prefix_lifecycle(
            &igp_v6_msg("2001:db8:1::", 64, 10, 254),
            &igp_v6_msg("2001:db8:1::", 64, 100, 254),
            |s| metric_v6(s, "2001:db8:1::7"),
        );
    }

    #[test]
    fn initial_dump_matches_incremental_state_in_any_order() {
        let msgs = [
            igp_v4_msg("198.51.100.0", 24, 100, 254),
            igp_v4_msg("198.51.100.0", 24, 10, 254),
            igp_v6_msg("2001:db8:1::", 64, 100, 254),
            igp_v6_msg("2001:db8:1::", 64, 10, 254),
        ];
        let mut incremental = FibSnapshot::new();
        for m in &msgs {
            apply_new(&mut incremental, m, CREATE, 254);
        }
        for order in [[0, 1, 2, 3], [1, 0, 3, 2]] {
            let mut dumped = FibSnapshot::new();
            for i in order {
                apply_dumped(&mut dumped, &msgs[i], 254);
            }
            assert_eq!(metric_v4(&dumped, "198.51.100.7"), Some(10));
            assert_eq!(metric_v6(&dumped, "2001:db8:1::7"), Some(10));
            assert_eq!(dumped.v4.len(), incremental.v4.len());
            assert_eq!(dumped.v6.len(), incremental.v6.len());
            // Events that arrived during the dump are replayed afterwards; the
            // replay must not change anything.
            for m in &msgs {
                assert!(!apply_new(&mut dumped, m, CREATE, 254));
            }
        }
    }

    #[test]
    fn duplicate_notification_is_not_a_change() {
        let mut snap = FibSnapshot::new();
        let msg = igp_v4_msg("192.168.0.0", 24, 10, 254);
        assert!(apply_new(&mut snap, &msg, CREATE, 254));
        assert!(!apply_new(&mut snap, &msg, CREATE, 254));
        let msg6 = igp_v6_msg("2001:db8::", 32, 50, 254);
        assert!(apply_new(&mut snap, &msg6, CREATE, 254));
        assert!(!apply_new(&mut snap, &msg6, CREATE, 254));
        assert_eq!((snap.v4.len(), snap.v6.len()), (1, 1));
    }

    #[test]
    fn delete_of_absent_route_is_not_a_change() {
        let mut snap = FibSnapshot::new();
        apply_new(
            &mut snap,
            &igp_v4_msg("192.168.0.0", 24, 10, 254),
            CREATE,
            254,
        );
        // Same prefix, different priority: a different route, so nothing goes.
        assert!(!apply_del(
            &mut snap,
            &igp_v4_msg("192.168.0.0", 24, 20, 254),
            254
        ));
        assert!(!apply_del(
            &mut snap,
            &igp_v6_msg("2001:db8::", 32, 0, 254),
            254
        ));
        assert_eq!(snap.v4.len(), 1);
    }

    // ── Other identity selectors ─────────────────────────────────────────────

    #[test]
    fn same_prefix_in_two_tables_are_distinct_when_tracking_all_tables() {
        let mut snap = FibSnapshot::new();
        let main = igp_v4_msg("10.0.0.0", 8, 10, 254);
        let other = igp_v4_msg("10.0.0.0", 8, 10, 100);
        assert!(apply_new(&mut snap, &main, CREATE, 0));
        assert!(apply_new(&mut snap, &other, CREATE, 0));
        assert_eq!(snap.v4.len(), 2);
        assert!(apply_del(&mut snap, &main, 0));
        assert_eq!(
            metric_v4(&snap, "10.1.1.1"),
            Some(10),
            "table 100's route remains"
        );
    }

    #[test]
    fn tos_route_neither_overwrites_nor_serves_best_effort_lookups() {
        // fib_table_lookup: `if (fa->fa_dscp && !fib_dscp_masked_match(...))
        // continue;` — a DSCP-specific alias does not match other traffic.
        let mut snap = FibSnapshot::new();
        let plain = igp_v4_msg("10.0.0.0", 8, 50, 254);
        let mut tos = igp_v4_msg("10.0.0.0", 8, 5, 254);
        tos.header.tos = 0x10;
        apply_new(&mut snap, &plain, CREATE, 254);
        assert!(apply_new(&mut snap, &tos, CREATE, 254));
        assert_eq!(metric_v4(&snap, "10.1.1.1"), Some(50));
        assert!(apply_del(&mut snap, &tos, 254));
        assert_eq!(metric_v4(&snap, "10.1.1.1"), Some(50));
        assert!(apply_del(&mut snap, &plain, 254));
        assert!(
            !apply_new(&mut FibSnapshot::new(), &tos, CREATE, 1),
            "wrong table"
        );
        apply_new(&mut snap, &tos, CREATE, 254);
        assert_eq!(
            metric_v4(&snap, "10.1.1.1"),
            None,
            "only a TOS route: no best-effort route"
        );
    }

    #[test]
    fn appended_ipv4_aliases_in_one_slot_are_deleted_individually() {
        // `ip route append`: same [prefix, dscp, priority], different next hop.
        let mut snap = FibSnapshot::new();
        let a = with_gateway(igp_v4_msg("10.0.0.0", 8, 10, 254), "192.0.2.1");
        let b = with_gateway(igp_v4_msg("10.0.0.0", 8, 10, 254), "192.0.2.2");
        assert!(apply_new(&mut snap, &a, CREATE, 254));
        assert!(apply_new(&mut snap, &b, APPEND, 254));
        assert!(apply_del(&mut snap, &a, 254));
        assert_eq!(
            metric_v4(&snap, "10.1.1.1"),
            Some(10),
            "b is still installed"
        );
    }

    // ── NLM_F_REPLACE ────────────────────────────────────────────────────────

    #[test]
    fn ipv4_replace_swaps_the_slots_first_alias_without_a_delete() {
        let mut snap = FibSnapshot::new();
        let old = with_gateway(igp_v4_msg("10.0.0.0", 8, 10, 254), "192.0.2.1");
        let new = with_gateway(igp_v4_msg("10.0.0.0", 8, 10, 254), "192.0.2.2");
        apply_new(&mut snap, &old, CREATE, 254);
        assert!(apply_new(&mut snap, &new, REPLACE, 254));
        assert_eq!(snap.v4.len(), 1);
        assert!(!apply_del(&mut snap, &old, 254), "the old alias is gone");
        assert!(apply_del(&mut snap, &new, 254));
    }

    #[test]
    fn bgp_replacing_an_igp_route_removes_it_from_the_snapshot() {
        // A speaker installing with NLM_F_REPLACE (FibWriter never does): with
        // the same prefix and priority as an IGP route, the kernel replaces the
        // IGP alias; the only notification is RTM_NEWROUTE for the BGP route.
        let mut snap = FibSnapshot::new();
        apply_new(&mut snap, &igp_v4_msg("10.0.0.0", 8, 20, 254), CREATE, 254);
        apply_new(
            &mut snap,
            &igp_v6_msg("2001:db8::", 32, 20, 254),
            CREATE,
            254,
        );
        assert!(apply_new(
            &mut snap,
            &bgp_v4_msg("10.0.0.0", 8, 254),
            REPLACE,
            254
        ));
        assert!(apply_new(
            &mut snap,
            &bgp_v6_msg("2001:db8::", 32, 254),
            REPLACE,
            254
        ));
        assert_eq!(snap.routes_v4().count() + snap.routes_v6().count(), 0);
    }

    // ── PR #122 review: untracked routes in the same slot / ECMP set ─────────

    #[test]
    fn replacing_a_leading_bgp_alias_keeps_the_static_alias_behind_it() {
        // Kernel slot order [BGP via .1, static dev]. fib_table_insert with
        // NLM_F_REPLACE swaps `fa_first` — the BGP alias — and leaves the
        // static alias in place.
        let bgp1 = with_oif(
            with_gateway(bgp_v4_msg("198.18.1.0", 24, 254), "192.0.2.1"),
            2,
        );
        let bgp2 = with_oif(
            with_gateway(bgp_v4_msg("198.18.1.0", 24, 254), "192.0.2.2"),
            2,
        );
        let mut static_route = with_oif(igp_v4_msg("198.18.1.0", 24, 20, 254), 2);
        static_route.header.protocol = RouteProtocol::Static;

        // Through the initial dump (kernel order) ...
        let mut dumped = FibSnapshot::new();
        apply_dumped(&mut dumped, &bgp1, 254);
        apply_dumped(&mut dumped, &static_route, 254);
        // ... and incrementally: static first, then BGP prepended
        // (NLM_F_CREATE without NLM_F_APPEND goes to the front).
        let mut incremental = FibSnapshot::new();
        apply_new(&mut incremental, &static_route, CREATE, 254);
        assert!(!apply_new(
            &mut incremental,
            &bgp1,
            netlink_packet_core::NLM_F_CREATE,
            254
        ));

        for snap in [&mut dumped, &mut incremental] {
            assert_eq!(metric_v4(snap, "198.18.1.7"), Some(20));
            assert!(
                !apply_new(snap, &bgp2, REPLACE, 254),
                "only the BGP alias was replaced"
            );
            assert_eq!(
                metric_v4(snap, "198.18.1.7"),
                Some(20),
                "static alias survives"
            );
            assert!(!apply_del(snap, &bgp1, 254), "the old BGP alias is gone");
            assert!(
                !apply_del(snap, &bgp2, 254),
                "untracked: no change signalled"
            );
            assert!(apply_del(snap, &static_route, 254));
            assert_eq!(metric_v4(snap, "198.18.1.7"), None);
        }
    }

    /// A one-leg IPv6 message (`RTM_DELROUTE` of one sibling, or a single add).
    fn v6_leg(prefix: &str, gw: &str, protocol: RouteProtocol) -> RouteMessage {
        let mut msg = with_oif(with_gateway(igp_v6_msg(prefix, 64, 10, 254), gw), 2);
        msg.header.protocol = protocol;
        msg
    }

    /// The single dump message for an ECMP set: `fib6_dump_node` dumps the set
    /// once, headed by its first sibling, then skips the other siblings.
    fn v6_set_dump(prefix: &str, first: RouteProtocol, legs: &[&str]) -> RouteMessage {
        let legs: Vec<_> = legs.iter().map(|gw| (*gw, 2)).collect();
        let mut msg = ecmp_v6_msg(prefix, 64, 10, &legs);
        msg.header.protocol = first;
        msg
    }

    #[test]
    fn dumped_static_ecmp_set_keeps_the_surviving_sibling() {
        // PR #122 review round 2: both siblings are static, but the dump
        // describes only the first. Deleting it must leave the second usable.
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(
                "2001:db8:200::",
                RouteProtocol::Static,
                &["fe80::1", "fe80::2"],
            ),
            254,
        );
        assert_eq!(snap.routes_v6().count(), 2);
        assert!(apply_del(
            &mut snap,
            &v6_leg("2001:db8:200::", "fe80::1", RouteProtocol::Static),
            254
        ));
        assert_eq!(metric_v6(&snap, "2001:db8:200::1"), Some(10));
        assert!(apply_del(
            &mut snap,
            &v6_leg("2001:db8:200::", "fe80::2", RouteProtocol::Static),
            254
        ));
        assert_eq!(metric_v6(&snap, "2001:db8:200::1"), None);
    }

    #[test]
    fn dumped_all_bgp_ecmp_set_is_not_igp_reachability() {
        // PR #122 review round 3: two BGP siblings and nothing else. Live
        // events report each BGP route, so the running snapshot has no path;
        // a restart's dump must agree.
        let mut live = FibSnapshot::new();
        apply_new(
            &mut live,
            &v6_leg("2001:db8:203::", "fe80::1", RouteProtocol::Bgp),
            APPEND,
            254,
        );
        let second = v6_set_dump(
            "2001:db8:203::",
            RouteProtocol::Bgp,
            &["fe80::2", "fe80::1"],
        );
        apply_new(&mut live, &second, APPEND, 254);
        assert_eq!(metric_v6(&live, "2001:db8:203::1"), None);

        let mut dumped = FibSnapshot::new();
        apply_dumped(
            &mut dumped,
            &v6_set_dump(
                "2001:db8:203::",
                RouteProtocol::Bgp,
                &["fe80::1", "fe80::2"],
            ),
            254,
        );
        assert_eq!(
            metric_v6(&dumped, "2001:db8:203::1"),
            None,
            "dump agrees with live"
        );
        assert_eq!(dumped.v6.len(), 2, "both siblings mirrored");
    }

    #[test]
    fn dumped_mixed_ecmp_set_headed_by_bgp_follows_the_documented_inference() {
        // The dump message for a BGP-first static+BGP set is the same as for
        // an all-BGP set, so the static sibling is inferred to be BGP. That is
        // the documented cost of keeping all-BGP sets out (see the `route`
        // module docs). A later message reporting the static route fixes it.
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(
                "2001:db8:202::",
                RouteProtocol::Bgp,
                &["fe80::1", "fe80::2"],
            ),
            254,
        );
        assert_eq!(metric_v6(&snap, "2001:db8:202::1"), None);
        let reported = v6_leg("2001:db8:202::", "fe80::2", RouteProtocol::Static);
        assert!(apply_new(&mut snap, &reported, REPLACE, 254));
        assert_eq!(metric_v6(&snap, "2001:db8:202::1"), Some(10));
        assert!(apply_del(&mut snap, &reported, 254));
        assert!(!apply_del(
            &mut snap,
            &v6_leg("2001:db8:202::", "fe80::1", RouteProtocol::Bgp),
            254
        ));
        assert_eq!(snap.v6.len(), 0);
    }

    #[test]
    fn dumped_mixed_ecmp_set_headed_by_static_clears_after_both_deletes() {
        // Review round 1: the BGP sibling's protocol is not in the dump, so it
        // is inferred to be static (the documented mixed-set limit) and counts
        // until deleted; its delete must be applied.
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(
                "2001:db8:99::",
                RouteProtocol::Static,
                &["fe80::1", "fe80::2"],
            ),
            254,
        );
        assert_eq!(metric_v6(&snap, "2001:db8:99::1"), Some(10));
        assert!(apply_del(
            &mut snap,
            &v6_leg("2001:db8:99::", "fe80::1", RouteProtocol::Static),
            254
        ));
        assert!(apply_del(
            &mut snap,
            &v6_leg("2001:db8:99::", "fe80::2", RouteProtocol::Bgp),
            254
        ));
        assert_eq!(metric_v6(&snap, "2001:db8:99::1"), None);
        assert_eq!(snap.v6.len(), 0);
    }

    #[test]
    fn incremental_mixed_ecmp_set_knows_each_siblings_protocol() {
        // Single-route appends: each RTM_NEWROUTE is headed by the route it
        // adds (fib6_add_rt2node → inet6_rt_notify(rt)), so protocols are known.
        let mut snap = FibSnapshot::new();
        apply_new(
            &mut snap,
            &v6_leg("2001:db8:99::", "fe80::1", RouteProtocol::Static),
            APPEND,
            254,
        );
        let mut bgp_added =
            v6_set_dump("2001:db8:99::", RouteProtocol::Bgp, &["fe80::2", "fe80::1"]);
        bgp_added.header.protocol = RouteProtocol::Bgp;
        assert!(!apply_new(&mut snap, &bgp_added, APPEND, 254));
        assert_eq!(
            snap.routes_v6().count(),
            1,
            "only the static sibling is tracked"
        );
        assert!(apply_del(
            &mut snap,
            &v6_leg("2001:db8:99::", "fe80::1", RouteProtocol::Static),
            254
        ));
        assert_eq!(
            metric_v6(&snap, "2001:db8:99::1"),
            None,
            "the remaining sibling is BGP"
        );
        assert!(!apply_del(
            &mut snap,
            &v6_leg("2001:db8:99::", "fe80::2", RouteProtocol::Bgp),
            254
        ));
        assert_eq!(snap.v6.len(), 0);
    }

    // ── Re-reading a set after a delete ──────────────────────────────────────
    //
    // fib6_dump_node describes a set through its first sibling; after that
    // sibling is deleted a dump describes the next one, and a lone route in
    // full (rt6_fill_node with no siblings emits no RTA_MULTIPATH).

    fn slot_of(msg: &RouteMessage) -> RouteSlotV6 {
        decode_v6(msg)[0].slot
    }

    /// An `RTM_DELROUTE` notification for `msg`, tracking the main table.
    fn delete_update(msg: &RouteMessage) -> NetlinkRouteUpdate {
        let msg = NetlinkMessage::from(RouteNetlinkMessage::DelRoute(msg.clone()));
        match notification(msg, 254) {
            Some(Notification::Route(update)) => update,
            other => panic!("not a route notification: {other:?}"),
        }
    }

    /// Applies an `RTM_DELROUTE` the way the supervisor does; returns the
    /// slots it would re-read.
    fn delete_event(snap: &mut FibSnapshot, msg: &RouteMessage) -> HashSet<RouteSlotV6> {
        let (_, reread) = supervisor::apply_update(snap, &delete_update(msg));
        reread.into_iter().collect()
    }

    /// Applies the kernel's answer to a re-read the way the supervisor's
    /// `reread_sets` does, with the sets picked out as `reread` picks them.
    fn reread_answer(
        snap: &mut FibSnapshot,
        slots: HashSet<RouteSlotV6>,
        dump: &[RouteMessage],
    ) -> bool {
        let mut changed = false;
        for (filter, slots) in supervisor::reread_groups(snap, slots) {
            assert_eq!(filter.table, TableId::MAIN);
            for set in dump.iter().filter_map(|m| wanted_set(m, &slots)) {
                changed |= snap.v6.redescribe(set);
            }
        }
        changed
    }

    #[test]
    fn deleting_the_described_bgp_sibling_rereads_and_restores_the_static_path() {
        let prefix = "2001:db8:202::";
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(prefix, RouteProtocol::Bgp, &["fe80::1", "fe80::2"]),
            254,
        );
        let bgp = v6_leg(prefix, "fe80::1", RouteProtocol::Bgp);
        let reread = delete_event(&mut snap, &bgp);
        assert_eq!(reread, HashSet::from([slot_of(&bgp)]));
        assert_eq!(
            metric_v6(&snap, "2001:db8:202::1"),
            None,
            "before the re-read"
        );

        // The dump now holds the static route on its own, among others.
        let unrelated = v6_leg("2001:db8:300::", "fe80::2", RouteProtocol::Static);
        let lone_static = v6_leg(prefix, "fe80::2", RouteProtocol::Static);
        assert!(reread_answer(&mut snap, reread, &[unrelated, lone_static]));
        assert_eq!(metric_v6(&snap, "2001:db8:202::1"), Some(10));
        assert_eq!(
            snap.routes_v6().count(),
            1,
            "the unrelated route is not added"
        );
    }

    #[test]
    fn deleting_the_described_static_sibling_rereads_and_drops_the_bgp_path() {
        let prefix = "2001:db8:99::";
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(prefix, RouteProtocol::Static, &["fe80::1", "fe80::2"]),
            254,
        );
        let reread = delete_event(&mut snap, &v6_leg(prefix, "fe80::1", RouteProtocol::Static));
        assert_eq!(
            metric_v6(&snap, "2001:db8:99::1"),
            Some(10),
            "inferred static"
        );
        let lone_bgp = v6_leg(prefix, "fe80::2", RouteProtocol::Bgp);
        assert!(reread_answer(&mut snap, reread, &[lone_bgp]));
        assert_eq!(metric_v6(&snap, "2001:db8:99::1"), None);
        assert_eq!(snap.v6.len(), 1, "still mirrored, as BGP");
    }

    #[test]
    fn reread_of_a_larger_set_settles_its_new_first_sibling() {
        // [B, S, S] dumped: both static siblings are inferred BGP. After B is
        // deleted the kernel describes the first static route and lists the
        // other under its protocol.
        let prefix = "2001:db8:210::";
        let mut snap = FibSnapshot::new();
        apply_dumped(
            &mut snap,
            &v6_set_dump(
                prefix,
                RouteProtocol::Bgp,
                &["fe80::1", "fe80::2", "fe80::3"],
            ),
            254,
        );
        let reread = delete_event(&mut snap, &v6_leg(prefix, "fe80::1", RouteProtocol::Bgp));
        let answer = v6_set_dump(prefix, RouteProtocol::Static, &["fe80::2", "fe80::3"]);
        assert!(reread_answer(&mut snap, reread, &[answer]));
        let got: Vec<_> = snap.routes_v6().map(|r| r.protocol_inferred).collect();
        assert_eq!(got, [false, true], "the third is still a guess");
        assert_eq!(metric_v6(&snap, "2001:db8:210::1"), Some(10));
    }

    #[test]
    fn deletes_that_leave_no_inferred_route_are_not_reread() {
        let prefix = "2001:db8:211::";
        // A set created by one request: every leg's protocol is known.
        let mut created = FibSnapshot::new();
        apply_new(
            &mut created,
            &v6_set_dump(prefix, RouteProtocol::Static, &["fe80::1", "fe80::2"]),
            CREATE,
            254,
        );
        let first = v6_leg(prefix, "fe80::1", RouteProtocol::Static);
        assert!(delete_event(&mut created, &first).is_empty());

        // Deleting the inferred leg leaves only the described one.
        let mut dumped = FibSnapshot::new();
        let set = v6_set_dump(prefix, RouteProtocol::Bgp, &["fe80::1", "fe80::2"]);
        apply_dumped(&mut dumped, &set, 254);
        let mut other = dumped.clone();
        assert!(
            delete_event(
                &mut dumped,
                &v6_leg(prefix, "fe80::2", RouteProtocol::Static)
            )
            .is_empty()
        );
        // Deleting the whole set in one message leaves nothing.
        assert!(delete_event(&mut other, &set).is_empty());
        assert!(other.v6.is_empty());

        // Deleting a sibling other than the head: a dump still describes the
        // known head, so a re-read would repeat it.
        let mut three = FibSnapshot::new();
        apply_dumped(
            &mut three,
            &v6_set_dump(
                prefix,
                RouteProtocol::Bgp,
                &["fe80::1", "fe80::2", "fe80::3"],
            ),
            254,
        );
        assert!(
            delete_event(&mut three, &v6_leg(prefix, "fe80::3", RouteProtocol::Bgp)).is_empty()
        );
        assert_eq!(
            delete_event(&mut three, &v6_leg(prefix, "fe80::1", RouteProtocol::Bgp)).len(),
            1,
            "deleting the head does"
        );

        // IPv4, and routes in a table we do not track, never are.
        let mut snap = FibSnapshot::new();
        let v4 = igp_v4_msg("10.0.0.0", 8, 10, 254);
        apply_new(&mut snap, &v4, CREATE, 254);
        assert!(delete_event(&mut snap, &v4).is_empty());
        assert_eq!(
            delete_update(&igp_v6_msg("2001:db8::", 32, 10, 200)).deleted_v6(),
            None
        );
    }

    #[test]
    fn reread_groups_by_table_and_device_and_skips_settled_slots() {
        // Dumped BGP-first pairs whose head has since been deleted, so the
        // inferred second route heads each set.
        let mut snap = FibSnapshot::new();
        let mut headless = |prefix: &str, oif: u32, table: u32| {
            let mut msg = v6_set_dump(prefix, RouteProtocol::Bgp, &["fe80::1", "fe80::2"]);
            if let Some(RouteAttribute::MultiPath(legs)) = msg
                .attributes
                .iter_mut()
                .find(|a| matches!(a, RouteAttribute::MultiPath(_)))
            {
                for leg in legs {
                    leg.interface_index = oif;
                }
            }
            msg.attributes.push(RouteAttribute::Table(table));
            apply_dumped(&mut snap, &msg, 0);
            let legs = decode_v6(&msg);
            snap.v6.remove(&legs[0]);
            legs[1].clone()
        };
        let a = headless("2001:db8:1::", 2, 254).slot;
        let b = headless("2001:db8:2::", 2, 254).slot;
        let c = headless("2001:db8:3::", 3, 254).slot;
        let d = headless("2001:db8:4::", 2, 300).slot;
        // A later event in the same burst reported this one's protocol.
        let settled = headless("2001:db8:5::", 2, 254);
        snap.v6.upsert(settled.clone(), Position::Back);
        let settled = settled.slot;

        let groups = supervisor::reread_groups(&snap, HashSet::from([a, b, c, d, settled]));
        let filter = |table, oif| RereadFilter {
            table,
            oif: NonZeroU32::new(oif),
        };
        let main = TableId::MAIN;
        let other = TableId::new(300).unwrap();
        assert_eq!(
            groups,
            HashMap::from([
                (filter(main, 2), HashSet::from([a, b])),
                (filter(main, 3), HashSet::from([c])),
                (filter(other, 2), HashSet::from([d])),
            ])
        );
    }

    #[test]
    fn reread_request_obeys_the_strict_dump_rules() {
        // ip_valid_fib_dump_req rejects a nonzero rtm_dst_len, rtm_src_len,
        // rtm_tos or rtm_scope and accepts only RTA_TABLE and RTA_OIF; a
        // nonzero rtm_protocol or rtm_type would filter by the described
        // route's protocol or type. Without RTA_DST rtnetlink sends
        // NLM_F_DUMP.
        let msg = reread_request(RereadFilter {
            table: TableId::new(300).unwrap(),
            oif: NonZeroU32::new(7),
        });
        assert_eq!(msg.header.address_family, AddressFamily::Inet6);
        assert_eq!(
            (
                msg.header.destination_prefix_length,
                msg.header.source_prefix_length,
                msg.header.tos,
                u8::from(msg.header.scope),
                u8::from(msg.header.protocol),
                u8::from(msg.header.kind),
                msg.header.table,
            ),
            (0, 0, 0, 0, 0, 0, 0)
        );
        assert!(msg.header.flags.is_empty());
        assert_eq!(
            msg.attributes,
            [RouteAttribute::Table(300), RouteAttribute::Oif(7)]
        );
        let any_device = reread_request(RereadFilter {
            table: TableId::MAIN,
            oif: None,
        });
        assert_eq!(any_device.attributes, [RouteAttribute::Table(254)]);
    }

    #[test]
    fn multipath_append_legs_infer_the_described_siblings_protocol() {
        // ip6_route_mpath_notify reports the set's *first* sibling for an
        // NLM_F_APPEND multipath add, so the header says nothing about the
        // appended legs.
        let mut snap = FibSnapshot::new();
        let a = with_oif(
            with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::1"),
            2,
        );
        apply_new(&mut snap, &a, CREATE, 254);
        let appended = ecmp_v6_msg("2001:db8::", 32, 10, &[("fe80::1", 2), ("fe80::2", 2)]);
        assert!(apply_new(&mut snap, &appended, APPEND, 254));
        let inferred: Vec<_> = snap.routes_v6().map(|r| r.protocol_inferred).collect();
        assert!(inferred.contains(&true) && inferred.contains(&false));
        assert!(
            snap.routes_v6()
                .all(|r| r.protocol == u8::from(RouteProtocol::Ospf))
        );
        assert!(apply_del(&mut snap, &a, 254));
        assert_eq!(
            metric_v6(&snap, "2001:db8::1"),
            Some(10),
            "appended leg still a path"
        );
    }

    #[test]
    fn multipath_create_legs_share_the_header_protocol() {
        // Without NLM_F_APPEND, ip6_route_multipath_add reports its first new
        // route, and every leg not yet seen comes from the same request.
        let mut snap = FibSnapshot::new();
        let set = ecmp_v6_msg("2001:db8::", 32, 10, &[("fe80::1", 2), ("fe80::2", 3)]);
        assert!(apply_new(&mut snap, &set, CREATE, 254));
        assert_eq!(snap.routes_v6().count(), 2);
        let a = with_oif(
            with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::1"),
            2,
        );
        assert!(apply_del(&mut snap, &a, 254));
        assert_eq!(metric_v6(&snap, "2001:db8::1"), Some(10));
    }

    #[test]
    fn ipv6_ecmp_sibling_add_and_delete_track_each_sibling() {
        // Appending sibling B to A: one RTM_NEWROUTE listing [B, A]. Deleting
        // B alone: RTM_DELROUTE for B only (fib6_del_route clears the sibling
        // count before inet6_rt_notify).
        let mut snap = FibSnapshot::new();
        let a = with_oif(
            with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::1"),
            2,
        );
        let b = with_oif(
            with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::2"),
            3,
        );
        let both = ecmp_v6_msg("2001:db8::", 32, 10, &[("fe80::2", 3), ("fe80::1", 2)]);
        assert!(apply_new(&mut snap, &a, CREATE, 254));
        assert!(apply_new(&mut snap, &both, APPEND, 254));
        assert_eq!(snap.v6.len(), 2);
        assert!(apply_del(&mut snap, &b, 254));
        assert_eq!(
            metric_v6(&snap, "2001:db8::1"),
            Some(10),
            "sibling A survives"
        );
        assert!(apply_del(&mut snap, &a, 254));
        assert_eq!(metric_v6(&snap, "2001:db8::1"), None);
    }

    #[test]
    fn ipv6_delete_all_siblings_in_one_message() {
        // __ip6_del_rt_siblings with fc_delete_all_nh sends one RTM_DELROUTE
        // listing every sibling.
        let mut snap = FibSnapshot::new();
        let both = ecmp_v6_msg("2001:db8::", 32, 10, &[("fe80::1", 2), ("fe80::2", 3)]);
        apply_new(&mut snap, &both, CREATE, 254);
        assert!(apply_del(&mut snap, &both, 254));
        assert!(snap.v6.is_empty());
    }

    #[test]
    fn ipv6_replace_of_ecmp_set_removes_every_sibling() {
        // fib6_add_rt2node: "Replacing an ECMP route, remove all siblings".
        let mut snap = FibSnapshot::new();
        apply_new(
            &mut snap,
            &ecmp_v6_msg("2001:db8::", 32, 10, &[("fe80::1", 2), ("fe80::2", 3)]),
            CREATE,
            254,
        );
        let c = with_oif(
            with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::3"),
            4,
        );
        assert!(apply_new(&mut snap, &c, REPLACE, 254));
        assert_eq!(snap.v6.len(), 1);
        assert!(apply_del(&mut snap, &c, 254));
        assert!(snap.v6.is_empty());
    }

    #[test]
    fn ipv6_replace_leaves_other_metrics_alone() {
        let mut snap = FibSnapshot::new();
        apply_new(
            &mut snap,
            &igp_v6_msg("2001:db8::", 32, 10, 254),
            CREATE,
            254,
        );
        apply_new(
            &mut snap,
            &igp_v6_msg("2001:db8::", 32, 100, 254),
            CREATE,
            254,
        );
        let replacement = with_oif(igp_v6_msg("2001:db8::", 32, 100, 254), 9);
        assert!(apply_new(&mut snap, &replacement, REPLACE, 254));
        assert_eq!(snap.v6.len(), 2);
        assert_eq!(metric_v6(&snap, "2001:db8::1"), Some(10));
    }

    // ── Issue #57 acceptance: negative routes beneath a covering route ───────
    //
    // ip-route(8): blackhole/unreachable/prohibit destinations "are
    // unreachable"; a selected throw route terminates the lookup in the table
    // "pretending that no route was found". fib_table_lookup returns the
    // selected alias's fib_props error without backtracking to the covering
    // route; fib6_table_lookup likewise backtracks only when no route of the
    // node is selected.

    #[test]
    fn decode_reads_the_route_type() {
        let cases = [
            (
                RouteType::BlackHole,
                RouteKind::Reject(RejectKind::Blackhole),
            ),
            (
                RouteType::Unreachable,
                RouteKind::Reject(RejectKind::Unreachable),
            ),
            (RouteType::Prohibit, RouteKind::Reject(RejectKind::Prohibit)),
            (RouteType::Throw, RouteKind::Throw),
        ];
        for (rtm_type, kind) in cases {
            let v4 = decode_v4(&negative_v4_msg("10.0.0.0", 8, 5, rtm_type)).unwrap();
            assert_eq!(v4.route_kind(), Some(kind));
            assert_eq!(
                v4.next_hop,
                NextHopV4::Path(NextHopPath {
                    gateway: None,
                    oif: None,
                    onlink: false
                })
            );
            let v6 = decode_v6(&negative_v6_msg("2001:db8::", 32, 5, rtm_type));
            assert_eq!(v6.len(), 1);
            assert_eq!(v6[0].route_kind(), Some(kind));
            assert!(!v6[0].qualifies_for_ecmp());
        }
        assert_eq!(
            decode_v4(&igp_v4_msg("10.0.0.0", 8, 5, 254))
                .unwrap()
                .route_kind(),
            Some(RouteKind::Unicast)
        );
    }

    /// Covering unicast route, then each negative route beneath it, then the
    /// negative route's deletion, through the same entry points the event
    /// loop uses.
    fn negative_lifecycle(
        covering: &RouteMessage,
        negative: impl Fn(RouteType) -> RouteMessage,
        reachable: impl Fn(&FibSnapshot) -> bool,
        outside: impl Fn(&FibSnapshot) -> bool,
    ) {
        for kind in NEGATIVE_TYPES {
            let mut snap = FibSnapshot::new();
            assert!(apply_new(&mut snap, covering, CREATE, 254));
            assert!(reachable(&snap), "covered by the unicast route");

            let neg = negative(kind);
            assert!(
                apply_new(&mut snap, &neg, CREATE, 254),
                "{kind:?} is tracked"
            );
            assert!(
                !reachable(&snap),
                "{kind:?} beneath a covering route: unreachable"
            );
            assert!(outside(&snap), "{kind:?} only affects what it covers");

            assert!(apply_del(&mut snap, &neg, 254), "{kind:?} deleted");
            assert!(reachable(&snap), "{kind:?} deleted: reachability recovers");

            // The initial dump gives the same answer as the events.
            let mut dumped = FibSnapshot::new();
            apply_dumped(&mut dumped, &neg, 254);
            apply_dumped(&mut dumped, covering, 254);
            assert!(!reachable(&dumped), "{kind:?} from the dump");
        }
    }

    #[test]
    fn ipv4_negative_route_beneath_a_covering_route_is_unreachable() {
        negative_lifecycle(
            &with_gateway(igp_v4_msg("0.0.0.0", 0, 0, 254), "192.0.2.1"),
            |kind| negative_v4_msg("10.1.0.0", 16, 0, kind),
            |s| s.is_v4_reachable("10.1.2.3".parse().unwrap()),
            |s| s.igp_metric_v4("10.2.0.1".parse().unwrap()) == Some(0),
        );
    }

    #[test]
    fn ipv6_negative_route_beneath_a_covering_route_is_unreachable() {
        negative_lifecycle(
            &with_oif(with_gateway(igp_v6_msg("::", 0, 1024, 254), "fe80::1"), 2),
            |kind| negative_v6_msg("2001:db8:1::", 48, 1024, kind),
            |s| s.is_v6_reachable("2001:db8:1::3".parse().unwrap()),
            |s| s.igp_metric_v6("2001:db8:2::1".parse().unwrap()) == Some(1024),
        );
    }

    #[test]
    fn replacing_a_unicast_route_with_a_negative_one_is_followed() {
        // `ip route replace blackhole <prefix> metric <m>`: one RTM_NEWROUTE
        // with NLM_F_REPLACE and no RTM_DELROUTE for the unicast route.
        for kind in NEGATIVE_TYPES {
            let mut snap = FibSnapshot::new();
            apply_new(&mut snap, &igp_v4_msg("0.0.0.0", 0, 0, 254), CREATE, 254);
            apply_new(&mut snap, &igp_v4_msg("10.0.0.0", 8, 10, 254), CREATE, 254);
            let neg = negative_v4_msg("10.0.0.0", 8, 10, kind);
            assert!(apply_new(&mut snap, &neg, REPLACE, 254));
            assert_eq!(snap.v4.len(), 2, "{kind:?} took the unicast alias's place");
            assert_eq!(metric_v4(&snap, "10.1.1.1"), None, "{kind:?}");

            let mut snap = FibSnapshot::new();
            let gw = with_oif(
                with_gateway(igp_v6_msg("2001:db8::", 32, 10, 254), "fe80::1"),
                2,
            );
            apply_new(&mut snap, &gw, CREATE, 254);
            assert!(apply_new(
                &mut snap,
                &negative_v6_msg("2001:db8::", 32, 10, kind),
                REPLACE,
                254
            ));
            assert_eq!(snap.v6.len(), 1, "{kind:?}");
            assert_eq!(metric_v6(&snap, "2001:db8::1"), None, "{kind:?}");
        }
    }

    fn with_pref(
        mut msg: RouteMessage,
        pref: netlink_packet_route::route::RoutePreference,
    ) -> RouteMessage {
        msg.attributes.push(RouteAttribute::Preference(pref));
        msg
    }

    #[test]
    fn decode_v6_reads_route_preference() {
        use netlink_packet_route::route::RoutePreference as Pref;
        let plain = igp_v6_msg("2001:db8::", 32, 5, 254);
        assert_eq!(decode_v6(&plain)[0].preference, RoutePreference::Medium);
        for (wire, want) in [
            (Pref::High, RoutePreference::High),
            (Pref::Low, RoutePreference::Low),
            (Pref::Medium, RoutePreference::Medium),
            (Pref::Invalid, RoutePreference::Medium),
        ] {
            let msg = with_pref(igp_v6_msg("2001:db8::", 32, 5, 254), wire);
            assert_eq!(decode_v6(&msg)[0].preference, want, "{wire:?}");
        }
    }

    #[test]
    fn ipv6_high_preference_unicast_beats_an_earlier_negative_route_of_its_metric() {
        // Codex's reproduction on PR #123: blackhole fd59::/64 metric 100, then
        // a device route for the same prefix and metric appended with
        // RTA_PREF=high. rt6_score_route ranks the unicast route higher, so
        // RTM_GETROUTE succeeds; the snapshot must agree.
        use netlink_packet_route::route::RoutePreference as Pref;
        for kind in NEGATIVE_TYPES {
            let mut snap = FibSnapshot::new();
            assert!(apply_new(
                &mut snap,
                &negative_v6_msg("fd59::", 64, 100, kind),
                CREATE,
                254
            ));
            let uni = with_pref(with_oif(igp_v6_msg("fd59::", 64, 100, 254), 2), Pref::High);
            assert!(apply_new(&mut snap, &uni, APPEND, 254));
            assert!(snap.is_v6_reachable("fd59::1".parse().unwrap()), "{kind:?}");
            assert_eq!(metric_v6(&snap, "fd59::1"), Some(100));

            // A low-preference unicast route loses to a later negative route,
            // which the kernel always reports as medium.
            let mut snap = FibSnapshot::new();
            let low = with_pref(with_oif(igp_v6_msg("fd59::", 64, 100, 254), 2), Pref::Low);
            apply_new(&mut snap, &low, CREATE, 254);
            assert!(apply_new(
                &mut snap,
                &negative_v6_msg("fd59::", 64, 100, kind),
                APPEND,
                254
            ));
            assert!(
                !snap.is_v6_reachable("fd59::1".parse().unwrap()),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn negative_route_in_another_table_is_ignored() {
        let mut snap = FibSnapshot::new();
        apply_new(&mut snap, &igp_v4_msg("0.0.0.0", 0, 0, 254), CREATE, 254);
        let mut other = negative_v4_msg("10.0.0.0", 8, 0, RouteType::Unreachable);
        other.header.table = 100;
        assert!(!apply_new(&mut snap, &other, CREATE, 254));
        assert_eq!(metric_v4(&snap, "10.1.1.1"), Some(0));
    }

    #[test]
    fn untracked_replace_still_needs_a_valid_slot() {
        // A multicast route (never used) replacing into an empty slot changes
        // nothing; a malformed one is ignored.
        let mut snap = FibSnapshot::new();
        let mut multicast = igp_v4_msg("10.0.0.0", 8, 0, 254);
        multicast.header.kind = RouteType::Multicast;
        assert!(!apply_new(&mut snap, &multicast, REPLACE, 254));
        let mut multicast6 = igp_v6_msg("2001:db8::", 32, 0, 254);
        multicast6.header.kind = RouteType::Multicast;
        assert!(!apply_new(&mut snap, &multicast6, REPLACE, 254));
        assert!(!apply_new(
            &mut snap,
            &igp_v4_msg("10.0.0.1", 8, 0, 254),
            REPLACE,
            254
        ));
        assert!(!apply_new(
            &mut snap,
            &igp_v6_msg("2001:db8::1", 32, 0, 254),
            REPLACE,
            254
        ));
    }

    // ── The host's own addresses ────────────────────────────────────────────
    //
    // ip-route(8), "Route tables": "Table 255 [...] the local table maintained
    // by the kernel", and "local - the destinations are assigned to this host.
    // The packets are looped back and delivered locally." The expectations
    // follow from that and from RFC 4291 (scope of link-local and loopback).

    fn assigned(address: &str, kind: RouteType, table: u32) -> RouteMessage {
        let mut msg = match address.parse().unwrap() {
            IpAddr::V4(_) => igp_v4_msg(address, 32, 0, table),
            IpAddr::V6(_) => igp_v6_msg(address, 128, 0, table),
        };
        msg.header.protocol = RouteProtocol::Kernel;
        msg.header.kind = kind;
        with_oif(msg, 3)
    }

    fn owns(snap: &FibSnapshot, address: &str) -> bool {
        let address = address.parse().unwrap();
        let own = snap.is_own_address(address);
        assert_eq!(snap.own_addresses().contains(address), own, "{address}");
        own
    }

    /// Addresses come from table `local`, whichever table is tracked, by dump
    /// or by notification, and go with their route. They resolve nothing.
    #[test]
    fn the_hosts_addresses_are_followed_in_both_families() {
        for (address, neighbour) in [("10.0.0.1", "10.0.0.2"), ("2001:db8::1", "2001:db8::2")] {
            for table in [254, 100, 255, 0] {
                let msg = assigned(address, RouteType::Local, 255);
                let mut dumped = FibSnapshot::new();
                apply_dumped(&mut dumped, &msg, table);
                assert!(owns(&dumped, address), "{address}, tracking {table}");

                let mut snap = FibSnapshot::new();
                assert!(!owns(&snap, address));
                assert!(apply_new(&mut snap, &msg, CREATE, table), "signalled");
                assert!(!apply_new(&mut snap, &msg, CREATE, table), "only once");
                assert!(owns(&snap, address) && !owns(&snap, neighbour));
                assert!(snap.same_tracked(&dumped));
                assert!(!snap.same_tracked(&FibSnapshot::new()));
                assert_eq!(snap.routes_v4().count() + snap.routes_v6().count(), 0);

                assert!(apply_del(&mut snap, &msg, table), "signalled");
                assert!(!owns(&snap, address), "{address}, tracking {table}");
            }
        }
    }

    /// The same address on two interfaces is two routes: it stays the host's
    /// until both have gone.
    #[test]
    fn an_address_on_two_interfaces_is_own_until_both_are_removed() {
        for address in ["10.0.0.1", "2001:db8::1"] {
            let first = assigned(address, RouteType::Local, 255);
            let mut second = first.clone();
            second
                .attributes
                .retain(|a| !matches!(a, RouteAttribute::Oif(_)));
            let second = with_oif(second, 4);
            let mut snap = FibSnapshot::new();
            apply_new(&mut snap, &first, CREATE, 254);
            assert!(!apply_new(&mut snap, &second, APPEND, 254));
            assert!(!apply_del(&mut snap, &first, 254));
            assert!(owns(&snap, address));
            assert!(apply_del(&mut snap, &second, 254));
            assert!(!owns(&snap, address));
        }
    }

    /// Not own addresses: broadcast and anycast routes, an address in a VRF
    /// other than the tracked table, and unicast routes of table `local`,
    /// which do not resolve anything in the tracked table either.
    #[test]
    fn other_routes_of_the_local_table_and_other_vrfs_are_not_own_addresses() {
        let mut snap = FibSnapshot::new();
        for (address, kind, table) in [
            ("10.0.0.255", RouteType::Broadcast, 255),
            ("2001:db8::", RouteType::Anycast, 255),
            ("10.0.0.9", RouteType::Unicast, 255),
            ("10.0.0.1", RouteType::Local, 100),
            ("2001:db8::1", RouteType::Local, 100),
        ] {
            apply_new(&mut snap, &assigned(address, kind, table), CREATE, 254);
            assert!(!owns(&snap, address), "{address} {kind:?}");
        }
        assert!(!snap.is_v4_reachable("10.0.0.9".parse().unwrap()));
        // Tracking the VRF's table, its addresses are ours.
        let vrf = assigned("10.0.0.1", RouteType::Local, 100);
        apply_new(&mut snap, &vrf, CREATE, 100);
        assert!(owns(&snap, "10.0.0.1"));
    }

    /// RFC 4291 §2.5.6: a link-local address is "for use on a single link", so
    /// a neighbour on another link may have the one we have; §2.5.3: `::1` is
    /// every node's. Neither says that a next hop is this host.
    #[test]
    fn link_local_and_loopback_ipv6_addresses_do_not_identify_this_host() {
        let mut snap = FibSnapshot::new();
        for address in ["fe80::1", "::1"] {
            let msg = assigned(address, RouteType::Local, 255);
            apply_new(&mut snap, &msg, CREATE, 254);
            assert!(!owns(&snap, address), "{address}");
        }
    }

    /// `ip route add local 192.0.2.0/24 dev lo` assigns the whole prefix.
    #[test]
    fn a_prefix_assigned_to_the_host_is_all_its_own() {
        let mut snap = FibSnapshot::new();
        for mut msg in [
            igp_v4_msg("192.0.2.0", 24, 0, 255),
            igp_v6_msg("2001:db8:7::", 48, 0, 255),
        ] {
            msg.header.kind = RouteType::Local;
            assert!(apply_new(&mut snap, &msg, CREATE, 254));
        }
        assert!(owns(&snap, "192.0.2.77") && owns(&snap, "2001:db8:7::77"));
        assert!(!owns(&snap, "192.0.3.1") && !owns(&snap, "2001:db8:8::1"));
    }

    // ── Stale BGP routes in a writer's dump ─────────────────────────────────
    //
    // `FibWriter::bgp_routes` reports the routes in its table tagged
    // RTPROT_BGP (186 in <linux/rtnetlink.h>); RTPROT_OSPF (188) is not.

    #[test]
    fn a_dump_reports_bgp_routes_of_the_writers_table_only() {
        let v4 = |protocol: u8, table| {
            let mut msg = igp_v4_msg("10.0.0.0", 8, 20, table);
            msg.header.protocol = RouteProtocol::from(protocol);
            msg
        };
        let v6 = |protocol: u8, table| {
            let mut msg = igp_v6_msg("2001:db8::", 32, 20, table);
            msg.header.protocol = RouteProtocol::from(protocol);
            msg
        };
        let ten: Ipv4Addr = "10.0.0.0".parse().unwrap();
        let db8: Ipv6Addr = "2001:db8::".parse().unwrap();
        assert_eq!(bgp_route_v4(&v4(186, 254), 254), Some((ten, 8)));
        assert_eq!(bgp_route_v4(&v4(188, 254), 254), None);
        assert_eq!(bgp_route_v4(&v4(186, 200), 254), None);
        assert_eq!(bgp_route_v6(&v6(186, 254), 254), Some((db8, 32)));
        assert_eq!(bgp_route_v6(&v6(188, 254), 254), None);
        assert_eq!(bgp_route_v6(&v6(186, 200), 254), None);
    }

    // ── Snapshot supervisor port (issue #59) ─────────────────────────────────
    //
    // netlink-proto 0.12 closes a request's reply stream both after
    // NLMSG_DONE and when the connection shuts down, and turns ENOBUFS into an
    // NLMSG_OVERRUN message on the multicast channel (framed.rs). The kernel
    // copies a dumper's error into NLMSG_DONE and may flag any reply with
    // NLM_F_DUMP_INTR (netlink_dump_done, nl_dump_check_consistent).

    use futures::{executor::block_on, stream};
    use netlink_packet_core::{DoneMessage, ErrorMessage, NetlinkHeader};

    use crate::fib::supervisor::{DumpError, Family, Notification, RouteUpdate};

    fn reply(route: RouteMessage) -> NetlinkMessage<RouteNetlinkMessage> {
        NetlinkMessage::from(RouteNetlinkMessage::NewRoute(route))
    }

    fn done(code: i32, flags: u16) -> NetlinkMessage<RouteNetlinkMessage> {
        let mut msg = DoneMessage::default();
        msg.code = code;
        let mut header = NetlinkHeader::default();
        header.flags = flags;
        NetlinkMessage::new(header, NetlinkPayload::Done(msg))
    }

    fn dump_of(
        msgs: Vec<NetlinkMessage<RouteNetlinkMessage>>,
    ) -> (Result<bool, DumpError>, FibSnapshot) {
        let mut snap = FibSnapshot::new();
        let result = block_on(read_dump(stream::iter(msgs), &mut snap, 254, Keep::All));
        (result, snap)
    }

    #[test]
    fn a_dump_is_complete_only_with_its_done_message() {
        let routes = || {
            vec![
                reply(igp_v4_msg("10.0.0.0", 8, 10, 254)),
                reply(igp_v6_msg("2001:db8::", 32, 10, 254)),
            ]
        };
        let (result, snap) = dump_of(routes());
        assert!(
            matches!(result, Err(DumpError::ConnectionLost)),
            "a reply stream that just ends was cut short: {result:?}"
        );
        assert_eq!(
            snap.routes_v4().count(),
            1,
            "read, but the caller discards it"
        );

        let mut msgs = routes();
        msgs.push(done(0, 0));
        let (result, snap) = dump_of(msgs);
        assert!(!result.unwrap(), "not interrupted");
        assert_eq!((snap.routes_v4().count(), snap.routes_v6().count()), (1, 1));
    }

    /// Issue #187: `bgp_routes` took a list cut short for all there is.
    #[test]
    fn a_list_of_routes_is_whole_or_an_error() {
        let list = |msgs| {
            block_on(list_routes(stream::iter(msgs), |m| bgp_route_v4(m, 254)))
                .map_err(|e| (e.kind(), e.raw_os_error()))
        };
        let routes = || {
            vec![
                reply(bgp_v4_msg("10.0.0.0", 8, 254)),
                reply(igp_v4_msg("10.1.0.0", 16, 10, 254)),
            ]
        };
        let ends_with = |last| list(routes().into_iter().chain([last]).collect());
        assert_eq!(
            ends_with(done(0, 0)),
            Ok(vec![("10.0.0.0".parse().unwrap(), 8)])
        );
        assert_eq!(
            list(routes()),
            Err((io::ErrorKind::ConnectionAborted, None)),
            "cut short"
        );
        assert_eq!(
            ends_with(done(0, NLM_F_DUMP_INTR)),
            Err((io::ErrorKind::Interrupted, None))
        );
        let refused = ends_with(done(-libc::ENOBUFS, 0));
        assert_eq!(refused.unwrap_err().1, Some(libc::ENOBUFS));
    }

    /// The writer's own socket: a whole list ends with `NLMSG_DONE`, which
    /// must reach the reader. Reading needs no privilege.
    #[tokio::test]
    async fn the_writers_connection_passes_on_the_end_of_a_dump() {
        let writer = FibWriter::new(254, 20).expect("netlink socket");
        for _ in 0..50 {
            match writer.bgp_routes().await {
                // Another process changed the host's table.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => {
                    other.expect("a complete list");
                    return;
                }
            }
        }
        panic!("the host's table never stopped changing");
    }

    /// A dump for a check leaves out what no lookup uses, but nothing it
    /// cannot tell.
    #[test]
    fn a_dump_for_a_check_keeps_what_a_lookup_can_use() {
        let mut own = igp_v4_msg("10.0.0.1", 32, 0, 255);
        own.header.kind = RouteType::Local;
        let mut multicast = igp_v6_msg("ff00::", 8, 256, 255);
        multicast.header.kind = RouteType::Multicast;
        let mut set = ecmp_v6_msg("2001:db8:2::", 48, 10, &[("fe80::1", 2), ("fe80::2", 2)]);
        set.header.protocol = RouteProtocol::Bgp;
        let read = |keep| {
            let msgs = vec![
                reply(igp_v4_msg("10.0.0.0", 8, 10, 254)),
                reply(bgp_v4_msg("10.1.0.0", 16, 254)),
                reply(own.clone()),
                reply(igp_v6_msg("2001:db8::", 32, 10, 254)),
                reply(bgp_v6_msg("2001:db8:1::", 48, 254)),
                reply(set.clone()),
                reply(multicast.clone()),
                done(0, 0),
            ];
            let mut snap = FibSnapshot::new();
            block_on(read_dump(stream::iter(msgs), &mut snap, 254, keep)).unwrap();
            snap
        };
        let (all, used) = (read(Keep::All), read(Keep::Used));
        assert!(all.same_tracked(&used));
        let sizes = |s: &FibSnapshot| (s.v4.len(), s.local_v4.len(), s.v6.len(), s.local_v6.len());
        assert_eq!(sizes(&all), (2, 1, 4, 1));
        assert_eq!(sizes(&used), (1, 1, 3, 0));
    }

    #[test]
    fn dump_intr_on_any_reply_or_the_done_message_marks_the_dump_interrupted() {
        let mut flagged = reply(igp_v4_msg("10.0.0.0", 8, 10, 254));
        flagged.header.flags |= NLM_F_DUMP_INTR;
        let (result, _) = dump_of(vec![flagged, done(0, 0)]);
        assert!(result.unwrap());

        let (result, _) = dump_of(vec![done(0, NLM_F_DUMP_INTR)]);
        assert!(result.unwrap());
    }

    #[test]
    fn a_dump_error_fails_the_dump() {
        const EBUSY: i32 = 16;
        let (result, _) = dump_of(vec![done(-EBUSY, 0)]);
        match result {
            Err(DumpError::Failed(e)) => assert_eq!(e.raw_os_error(), Some(EBUSY)),
            other => panic!("expected Failed(EBUSY), got {other:?}"),
        }

        let mut err = ErrorMessage::default();
        err.code = std::num::NonZeroI32::new(-EBUSY);
        let nack = NetlinkMessage::new(NetlinkHeader::default(), NetlinkPayload::Error(err));
        let (result, _) = dump_of(vec![nack]);
        match result {
            Err(DumpError::Failed(e)) => assert_eq!(e.raw_os_error(), Some(EBUSY)),
            other => panic!("expected Failed(EBUSY), got {other:?}"),
        }
    }

    #[test]
    fn multicast_messages_are_classified() {
        let overrun = NetlinkMessage::<RouteNetlinkMessage>::new(
            NetlinkHeader::default(),
            NetlinkPayload::Overrun(Vec::new()),
        );
        assert!(matches!(
            notification(overrun, 254),
            Some(Notification::Overrun)
        ));

        let new = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(igp_v6_msg(
            "2001:db8::",
            32,
            10,
            254,
        )));
        let Some(Notification::Route(update)) = notification(new, 254) else {
            panic!("RTM_NEWROUTE is a route notification");
        };
        assert_eq!(update.family(), Family::V6);

        // A route from another table or one installed by BGP changes nothing
        // in the snapshot but still counts as a change to that family.
        let bgp = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(bgp_v4_msg(
            "10.0.0.0", 8, 254,
        )));
        let Some(Notification::Route(update)) = notification(bgp, 254) else {
            panic!("a BGP route is still a route notification");
        };
        assert_eq!(update.family(), Family::V4);
        assert!(!update.apply(&mut FibSnapshot::new()));

        let mut mpls = igp_v4_msg("10.0.0.0", 8, 10, 254);
        mpls.header.address_family = AddressFamily::Mpls;
        let other = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(mpls));
        assert!(notification(other, 254).is_none());
    }

    #[test]
    fn route_updates_apply_with_their_header_flags() {
        let mut snap = FibSnapshot::new();
        let add = |metric, flags| {
            let mut msg = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(igp_v4_msg(
                "10.0.0.0", 8, metric, 254,
            )));
            msg.header.flags = flags;
            match notification(msg, 254) {
                Some(Notification::Route(u)) => u,
                _ => unreachable!(),
            }
        };
        assert!(add(10, 0).apply(&mut snap));
        // NLM_F_REPLACE replaces the slot's route rather than adding another.
        let mut replacing = igp_v4_msg("10.0.0.0", 8, 10, 254);
        replacing.header.protocol = RouteProtocol::Static;
        let mut msg = NetlinkMessage::from(RouteNetlinkMessage::NewRoute(replacing));
        msg.header.flags = NLM_F_REPLACE;
        let Some(Notification::Route(update)) = notification(msg, 254) else {
            unreachable!()
        };
        assert!(update.apply(&mut snap));
        assert_eq!(snap.routes_v4().count(), 1);
        assert_eq!(snap.routes_v4().next().unwrap().protocol, 4); // RTPROT_STATIC

        let mut gone = igp_v4_msg("10.0.0.0", 8, 10, 254);
        gone.header.protocol = RouteProtocol::Static;
        let del = NetlinkMessage::from(RouteNetlinkMessage::DelRoute(gone));
        let Some(Notification::Route(update)) = notification(del, 254) else {
            unreachable!()
        };
        assert!(update.apply(&mut snap));
        assert_eq!(snap.routes_v4().count(), 0);
    }
}
