//! Hears of the IPv4 route flushes the kernel does not notify (issue #184).
//!
//! `fib_table_flush` (`net/ipv4/fib_trie.c`) sends `RTM_DELROUTE` only for a
//! route whose preferred source address was removed (`fi->pfsrc_removed`). The
//! routes it removes otherwise are only implied by another message, one for
//! each thing that makes the kernel call it:
//!
//! - a link going down: `RTM_NEWLINK` without `IFF_UP` (`netif_close_many` in
//!   `net/core/dev.c`). Deleting a link, or moving it to or from a VRF, takes
//!   it down first;
//! - an interface losing its last IPv4 address: `RTM_DELADDR`
//!   (`fib_inetaddr_event` in `net/ipv4/fib_frontend.c`). The message does not
//!   say whether it was the last;
//! - a nexthop object deleted by request: `RTM_DELNEXTHOP` (`remove_nexthop` in
//!   `net/ipv4/nexthop.c`). One deleted with its link has no message, but the
//!   link does.
//!
//! IPv6 needs none of this: its deletions are notified, except those of a link
//! going down where `net.ipv6.route.skip_notify_on_dev_down` is set, and the
//! link's own message already starts a dump of both families.
//!
//! **Every one of these is sent before the flush**, so a dump requested on
//! hearing it could still list the routes. The kernel holds the RTNL mutex from
//! before the message until after the flush, and answers `RTM_GETLINK` for one
//! link only with that mutex held (`rtnl_getlink`; before it took the mutex
//! itself, `rtnetlink_rcv_msg` did). So once [`FlushFeed::barrier`] is
//! answered, every flush announced before it was asked has finished.
//!
//! The messages are read on a socket of their own, by their fixed headers
//! alone. `netlink-proto` drops a message its decoder rejects and only logs it,
//! and link messages carry dozens of attributes that differ between drivers and
//! kernel versions: a flush must not be missed for one of them.

use std::{convert::Infallible, io};

use futures::{
    Stream, StreamExt,
    channel::mpsc::{TryRecvError, UnboundedReceiver},
};
use libc::{IFF_UP, RTM_DELADDR, RTM_GETLINK, RTM_NEWLINK};
use netlink_packet_core::{
    NLM_F_REQUEST, NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload,
    NetlinkSerializable,
};
use rtnetlink::{
    MulticastGroup,
    proto::{ConnectionHandle, new_connection},
    sys::{AsyncSocket, SocketAddr, protocols::NETLINK_ROUTE},
};

use super::{linux::AbortOnDrop, supervisor::DumpError};

/// `<linux/rtnetlink.h>`; `libc` does not have it.
const RTM_DELNEXTHOP: u16 = 105;

/// `struct ifinfomsg` (`<linux/rtnetlink.h>`): family and padding (2 bytes),
/// type (2), then these three words.
const IFINFOMSG_LEN: usize = 16;
const IFI_INDEX: usize = 4;
const IFI_FLAGS: usize = 8;
const IFI_CHANGE: usize = 12;

/// `LOOPBACK_IFINDEX` (`<net/flow.h>`): `lo` has it in every namespace and
/// cannot be deleted.
const LOOPBACK: i32 = 1;

/// A message on this socket, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Message {
    /// The kernel may be about to flush IPv4 routes.
    Flush,
    /// Any other message.
    Other(u16),
    /// A request for link [`LOOPBACK`].
    GetLoopback,
}

impl NetlinkDeserializable for Message {
    type Error = Infallible;

    /// Never fails: a message that cannot be read is taken to announce a flush.
    fn deserialize(header: &NetlinkHeader, payload: &[u8]) -> Result<Self, Infallible> {
        let kind = header.message_type;
        let flush = match kind {
            RTM_DELADDR | RTM_DELNEXTHOP => true,
            RTM_NEWLINK => went_down(payload).unwrap_or(true),
            _ => false,
        };
        Ok(if flush {
            Self::Flush
        } else {
            Self::Other(kind)
        })
    }
}

impl NetlinkSerializable for Message {
    fn message_type(&self) -> u16 {
        RTM_GETLINK
    }

    fn buffer_len(&self) -> usize {
        IFINFOMSG_LEN
    }

    fn serialize(&self, buffer: &mut [u8]) {
        buffer[..IFINFOMSG_LEN].fill(0);
        buffer[IFI_INDEX..IFI_INDEX + 4].copy_from_slice(&LOOPBACK.to_ne_bytes());
    }
}

/// Whether an `RTM_NEWLINK` message says its link has just gone down. A link
/// that is down and changes otherwise has no routes to lose, and the bridge
/// module sends messages of its own family about ports. `None` if the message
/// is cut short.
fn went_down(payload: &[u8]) -> Option<bool> {
    let up = IFF_UP.cast_unsigned();
    let word = |at: usize| {
        let bytes = payload.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_ne_bytes(bytes))
    };
    let family = libc::c_int::from(*payload.first()?);
    Some(family == libc::AF_UNSPEC && word(IFI_FLAGS)? & up == 0 && word(IFI_CHANGE)? & up != 0)
}

/// What this socket has to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlushNotice {
    /// The kernel may be flushing IPv4 routes without notifying them.
    Flushed,
    /// Messages were dropped (`ENOBUFS`), and a flush may have been in them.
    Overrun,
}

fn notice(message: &NetlinkMessage<Message>) -> Option<FlushNotice> {
    match message.payload {
        NetlinkPayload::Overrun(_) => Some(FlushNotice::Overrun),
        NetlinkPayload::InnerMessage(Message::Flush) => Some(FlushNotice::Flushed),
        _ => None,
    }
}

/// The socket and its connection task.
pub(super) struct FlushFeed {
    handle: ConnectionHandle<Message>,
    events: UnboundedReceiver<(NetlinkMessage<Message>, SocketAddr)>,
    _connection: AbortOnDrop,
}

impl FlushFeed {
    /// Must be called inside a tokio runtime: the connection task is spawned.
    pub(super) fn connect() -> io::Result<Self> {
        let (mut conn, handle, events) = new_connection::<Message>(NETLINK_ROUTE)?;
        let socket = conn.socket_mut().socket_mut();
        socket.bind(&SocketAddr::new(0, 0))?;
        socket.add_membership(MulticastGroup::Link as u32)?;
        socket.add_membership(MulticastGroup::Ipv4Ifaddr as u32)?;
        // A kernel without nexthop objects (before 5.3) has no such group and
        // answers EINVAL.
        match socket.add_membership(MulticastGroup::Nexthop as u32) {
            Err(e) if e.raw_os_error() != Some(libc::EINVAL) => return Err(e),
            _ => {}
        }
        Ok(Self {
            handle,
            events,
            _connection: AbortOnDrop(tokio::spawn(conn)),
        })
    }

    /// The next notice, or `None` once the connection has ended. Cancel safe.
    pub(super) async fn next(&mut self) -> Option<FlushNotice> {
        loop {
            let (message, _) = self.events.next().await?;
            if let Some(notice) = notice(&message) {
                return Some(notice);
            }
        }
    }

    /// A notice already received, or why there is none.
    pub(super) fn try_next(&mut self) -> Result<FlushNotice, TryRecvError> {
        loop {
            let (message, _) = self.events.try_recv()?;
            if let Some(notice) = notice(&message) {
                return Ok(notice);
            }
        }
    }

    /// Completes once every flush announced before this call has finished (see
    /// the module docs). Does not borrow the feed.
    pub(super) fn barrier(
        &self,
    ) -> impl Future<Output = Result<(), DumpError>> + Send + 'static + use<> {
        let mut header = NetlinkHeader::default();
        header.flags = NLM_F_REQUEST;
        let request =
            NetlinkMessage::new(header, NetlinkPayload::InnerMessage(Message::GetLoopback));
        let replies = self.handle.request(request, SocketAddr::new(0, 0));
        async move {
            let replies = replies.map_err(|_| DumpError::ConnectionLost)?;
            answered(replies).await
        }
    }
}

async fn answered(replies: impl Stream<Item = NetlinkMessage<Message>>) -> Result<(), DumpError> {
    let mut replies = std::pin::pin!(replies);
    match replies.next().await.map(|reply| reply.payload) {
        None => Err(DumpError::ConnectionLost),
        // An error can come from before the mutex was taken.
        Some(NetlinkPayload::Error(e)) => Err(DumpError::Failed(e.to_io())),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(kind: u16, payload: &[u8]) -> Message {
        let mut header = NetlinkHeader::default();
        header.message_type = kind;
        Message::deserialize(&header, payload).unwrap()
    }

    /// `struct ifinfomsg` as `<linux/rtnetlink.h>` lays it out.
    fn ifinfomsg(family: u8, flags: u32, change: u32) -> Vec<u8> {
        let mut m = vec![family, 0];
        m.extend(772_u16.to_ne_bytes());
        m.extend(9_i32.to_ne_bytes());
        m.extend(flags.to_ne_bytes());
        m.extend(change.to_ne_bytes());
        m
    }

    const UP: u32 = 0x1;
    const RUNNING: u32 = 0x40;

    #[test]
    fn a_link_that_went_down_announces_a_flush() {
        assert_eq!(read(16, &ifinfomsg(0, 0, UP | RUNNING)), Message::Flush);
        // Attributes no decoder knows, or broken ones, do not hide it.
        let mut odd = ifinfomsg(0, 0, UP | RUNNING);
        odd.extend([0xff; 7]);
        assert_eq!(read(16, &odd), Message::Flush);
        for (why, message) in [
            ("came up", ifinfomsg(0, UP | RUNNING, UP | RUNNING)),
            ("lost its carrier", ifinfomsg(0, UP, RUNNING)),
            ("changed while down", ifinfomsg(0, 0, 0)),
            ("is a bridge port", ifinfomsg(7, 0, UP)),
        ] {
            assert_eq!(read(16, &message), Message::Other(16), "{why}");
        }
    }

    #[test]
    fn a_deleted_address_or_nexthop_announces_a_flush() {
        assert_eq!(read(21, &[2, 24, 0, 0, 9, 0, 0, 0]), Message::Flush);
        assert_eq!(read(105, &[2, 0, 0, 0, 0, 0, 0, 0]), Message::Flush);
        for (what, kind) in [("RTM_NEWADDR", 20), ("RTM_NEWNEXTHOP", 104)] {
            assert_eq!(read(kind, &[2, 0, 0, 0]), Message::Other(kind), "{what}");
        }
    }

    #[test]
    fn a_link_message_too_short_to_read_counts_as_a_flush() {
        assert_eq!(read(16, &[]), Message::Flush);
        assert_eq!(read(16, &ifinfomsg(0, 0, UP)[..14]), Message::Flush);
    }

    #[tokio::test]
    async fn a_barrier_that_is_refused_or_cut_off_does_not_hold() {
        use futures::stream;
        let message = |payload| NetlinkMessage::new(NetlinkHeader::default(), payload);
        let reply = message(NetlinkPayload::InnerMessage(Message::Other(16)));
        assert!(answered(stream::iter([reply])).await.is_ok());

        let mut refusal = netlink_packet_core::ErrorMessage::default();
        refusal.code = std::num::NonZeroI32::new(-libc::ENOBUFS);
        let refused = message(NetlinkPayload::Error(refusal));
        let Err(DumpError::Failed(e)) = answered(stream::iter([refused])).await else {
            panic!("a refusal is a failure");
        };
        assert_eq!(e.raw_os_error(), Some(libc::ENOBUFS));

        assert!(matches!(
            answered(stream::empty()).await,
            Err(DumpError::ConnectionLost)
        ));
    }
}
