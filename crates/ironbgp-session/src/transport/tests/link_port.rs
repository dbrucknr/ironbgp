//! The connection's write side (`link.rs`): what `Outbound::queue` keeps
//! out of the buffer, and what `BgpWriter::abort` does to the connection.
//!
//! The expectations are the documented contracts, not the code's output:
//!
//! - `Outbound::queue`: "A KEEPALIVE or ROUTE-REFRESH identical to one still
//!   waiting to be written adds nothing: queuing it would grow the buffer
//!   without telling the peer anything." A ROUTE-REFRESH for another family
//!   (RFC 2918 §3: the message names one AFI/SAFI) does tell the peer
//!   something, so it is queued.
//! - `BgpWriter::abort`: "The connection is about to be dropped with data
//!   still unwritten: discard it rather than leave the kernel trying to
//!   deliver it". On TCP that is a close with a zero linger: an abort, which
//!   in ESTABLISHED state does "Send a reset segment", and "all segments
//!   queued for transmission ... should be flushed" (RFC 9293 §3.10.5). The
//!   tests read the option on the socket: the write half sends a FIN when
//!   dropped, before the close, so what the peer reads cannot tell the two
//!   apart.

use super::*;
use crate::message::RouteRefreshMessage;
use ironbgp_types::AfiSafi;

/// Nothing is ever written: every queued message stays waiting.
#[test]
fn a_route_refresh_identical_to_one_waiting_adds_nothing() {
    let mut link = Link::new(TrickleTransport(Trickle::default()));
    let v4 = || BgpMessage::RouteRefresh(RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST));
    let v6 = || BgpMessage::RouteRefresh(RouteRefreshMessage::new(AfiSafi::IPV6_UNICAST));

    assert_eq!(link.out.queue(v4()).unwrap(), 1, "the first is queued");
    assert_eq!(
        link.out.queue(v4()).unwrap(),
        0,
        "the same one again is not"
    );
    assert_eq!(link.out.queue(v6()).unwrap(), 1, "another family is");
    assert_eq!(link.out.queue(v6()).unwrap(), 0);
    // The same holds for KEEPALIVE, and an UPDATE is always queued.
    assert_eq!(link.out.queue(BgpMessage::Keepalive).unwrap(), 1);
    assert_eq!(link.out.queue(BgpMessage::Keepalive).unwrap(), 0);
    let update = || {
        BgpMessage::Update(UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        })
    };
    assert_eq!(link.out.queue(update()).unwrap(), 1);
    assert_eq!(link.out.queue(update()).unwrap(), 1);
}

/// Once the first has been written, an identical ROUTE-REFRESH is a new
/// request and is queued.
#[tokio::test]
async fn a_route_refresh_already_written_is_queued_again() {
    let mut link = Link::new(TrickleTransport(Trickle {
        room: 1,
        ..Trickle::default()
    }));
    let v4 = || BgpMessage::RouteRefresh(RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST));
    assert_eq!(link.out.queue(v4()).unwrap(), 1);
    link.out.flush_some().await.unwrap();
    assert!(!link.out.is_flushing(), "precondition: it was written");
    assert_eq!(link.out.queue(v4()).unwrap(), 1);
}

/// The linger option of the session's socket after its writer is given up,
/// with or without `abort`. Read through a second descriptor for the same
/// socket, since the writer owns the stream.
async fn linger_after(abort: bool) -> Option<Duration> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_peer, accepted) =
        tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), async {
            listener.accept().await.unwrap().0
        });
    let same_socket = socket2::SockRef::from(&accepted).try_clone().unwrap();
    let (_reader, mut writer) = FramedBgpTransport::from_stream(accepted).into_split();
    if abort {
        writer.abort();
    }
    same_socket.linger().unwrap()
}

/// RFC 9293 §3.10.5 ABORT: "Send a reset segment", and "all segments queued
/// for transmission ... should be flushed". On Linux a zero linger is what
/// makes `close()` do that.
#[tokio::test]
async fn an_aborted_connection_closes_with_a_reset() {
    assert_eq!(linger_after(true).await, Some(Duration::ZERO));
}

/// The control: without `abort` the close is the ordinary one.
#[tokio::test]
async fn a_connection_not_aborted_keeps_the_ordinary_close() {
    assert_eq!(linger_after(false).await, None);
}
