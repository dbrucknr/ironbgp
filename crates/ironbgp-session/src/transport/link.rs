//! The BGP message I/O port and one connection's write state.
//!
//! The session never waits for a write. A [`BgpWriter`] buffers a message
//! without blocking and is flushed concurrently with everything else the
//! session loop is waiting for, so a peer that stops reading cannot stop the
//! session reading, serving commands or running its timers.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::SocketAddr;

use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio_util::codec::{Decoder, FramedRead};

use super::sink::MessageSink;
use crate::framing::{BgpCodec, FramingError};
use crate::fsm::{ConnectionRecord, SendProgress, UpdatesWritten};
use crate::message::{AsnWidth, BgpMessage, MessageSizeLimit, RouteRefreshMessage};
use ironbgp_types::PeerType;

// ── Port traits ──────────────────────────────────────────────────────────────

/// A connected BGP message channel, split into the two directions the session
/// drives independently.
pub trait BgpTransport: Send + 'static {
    /// The receiving direction.
    type Reader: BgpReader;
    /// The sending direction.
    type Writer: BgpWriter;

    /// Split into the two directions.
    fn into_split(self) -> (Self::Reader, Self::Writer);

    /// This end's address on the connection, reported as
    /// `SessionInfo::local_addr` for a transport injected with `spawn_with`
    /// (a TCP session reports its socket's). The daemon sends it to the peer
    /// as its own next hop (RFC 4271 §5.1.3). Default: `None`, no address.
    fn local_addr(&self) -> Option<std::net::IpAddr> {
        None
    }
}

/// The receiving direction of a [`BgpTransport`].
pub trait BgpReader: Send + 'static {
    /// Read the next decoded BGP message from the peer. Returns `None` when
    /// the connection has closed cleanly.
    ///
    /// Must be cancel safe: the session drops this future whenever something
    /// else needs it first, and no message may be lost when it does.
    fn recv(
        &mut self,
    ) -> impl Future<Output = Option<Result<BgpMessage, FramingError>>> + Send + '_;

    /// Read the next message that has already arrived, without waiting. For a
    /// connection about to be dropped: nothing calls [`Self::recv`] again.
    /// `None` when nothing whole has arrived; otherwise as [`Self::recv`].
    ///
    /// Default implementation polls [`Self::recv`] once. A reader that learns
    /// of new data from an event loop must not rely on that: what has arrived
    /// may not have been reported to it yet.
    fn recv_arrived(&mut self) -> Option<Option<Result<BgpMessage, FramingError>>> {
        ready_now(self.recv())
    }

    /// Set how long a received message may be, from the capabilities this side
    /// advertised (RFC 8654 §3). Default implementation is a no-op.
    fn set_receive_limit(&mut self, _limit: MessageSizeLimit) {}

    /// Set the width of AS numbers on this session (RFC 6793 §4) for decoding
    /// received UPDATEs. Default implementation is a no-op.
    fn set_asn_width(&mut self, _width: AsnWidth) {}

    /// Set what kind of neighbor the peer is, for the RFC 7606 §7.5, §7.9
    /// and §7.10 handling of received UPDATEs. Default implementation is a
    /// no-op.
    fn set_peer_type(&mut self, _peer_type: PeerType) {}

    /// The two ends of the connection, this one first, and the peer's OPEN on
    /// it as it was on the wire, once [`Self::recv`] has returned it. Default:
    /// `None`, not kept.
    fn opened(&self) -> Option<(SocketAddr, SocketAddr, Bytes)> {
        None
    }

    /// Read and discard whatever the peer still sends, until it ends the
    /// connection or it fails.
    ///
    /// A closing connection is read this way, after [`BgpWriter::shut_down`],
    /// until it can be dropped without data left unread: closing a socket
    /// that has some makes the kernel reset the connection and discard what
    /// it has not sent yet (RFC 1122 §4.2.2.13), the NOTIFICATION among it.
    ///
    /// Must be cancel safe. Default implementation returns at once.
    fn discard_until_closed(&mut self) -> impl Future<Output = ()> + Send + '_ {
        std::future::ready(())
    }
}

/// How many whole messages one [`BgpWriter::flush`] call wrote.
///
/// Messages, not bytes: the session restarts the `SendHoldTimer` for a message
/// that has been sent (RFC 9687 §4.3), and part of one has not been.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessagesWritten(pub usize);

/// What the peer has acknowledged of the messages written to it
/// ([`BgpWriter::acknowledged`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acknowledged {
    /// Messages whose last byte the peer acknowledged since the last call.
    pub newly: usize,
    /// Whether any message is still unacknowledged or unwritten.
    pub outstanding: bool,
}

/// The sending direction of a [`BgpTransport`].
pub trait BgpWriter: Send + 'static {
    /// Encode and buffer one message without waiting, and return how many
    /// bytes it added. Each successful call buffers exactly one message. The session limits how much it queues before it waits
    /// for [`Self::flush`].
    ///
    /// # Errors
    ///
    /// If the connection is already known to be broken or the message cannot be
    /// encoded.
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize>;

    /// Write queued messages, oldest first, until at least one more of them
    /// has been written in full, and resolve with how many were. Zero means
    /// that nothing is queued. Call again for the rest.
    ///
    /// Must not stay pending once it has finished a message, however much is
    /// still queued behind it: this is the only way the session learns that a
    /// message was sent.
    ///
    /// Must be cancel safe: when this future is dropped, unwritten bytes stay
    /// queued and the next call carries on from them, and no finished message
    /// goes unreported.
    fn flush(&mut self) -> impl Future<Output = io::Result<MessagesWritten>> + Send + '_;

    /// What the peer has acknowledged of the messages written so far, if
    /// this transport can tell: on Linux TCP, from the kernel's count of
    /// unacknowledged bytes (`SIOCOUTQ`). The session counts a message as
    /// sent (RFC 9687 §4.3) when it is acknowledged, not when it is written
    /// (ADR-067), and calls this after every write so that nothing piles up.
    ///
    /// `None` when the transport cannot tell: then a written message counts
    /// as sent. Default implementation returns `None`.
    fn acknowledged(&mut self) -> Option<Acknowledged> {
        None
    }

    /// Set the width of AS numbers for encoding queued UPDATEs (RFC 6793 §4).
    /// Default implementation is a no-op.
    fn set_asn_width(&mut self, _width: AsnWidth) {}

    /// Set how long an encoded message may be, from the capabilities the peer
    /// advertised (RFC 8654 §4). [`Self::queue`] refuses a longer one.
    /// Default implementation is a no-op.
    fn set_send_limit(&mut self, _limit: MessageSizeLimit) {}

    /// This side's OPEN on this connection, as it was queued, once one was.
    /// Default: `None`, not kept.
    fn sent_open(&self) -> Option<Bytes> {
        None
    }

    /// The connection is about to be dropped with data still unwritten:
    /// discard it rather than leave the kernel trying to deliver it to a peer
    /// that is not reading. Default implementation is a no-op.
    fn abort(&mut self) {}

    /// Everything queued has been written: end this direction of the
    /// connection (a TCP FIN after the data), so that the peer reads to the
    /// end of what was sent and then sees the connection end. Default
    /// implementation is a no-op.
    fn shut_down(&mut self) {}
}

// ── Production transport ─────────────────────────────────────────────────────

pub(super) struct FramedBgpTransport {
    reader: SocketReader,
    writer: SocketWriter,
}

/// The most unsent bytes the kernel holds for a session (Linux
/// `TCP_NOTSENT_LOWAT`): about 16 UPDATEs of 4,096 octets.
///
/// Without it the kernel's send buffer autotunes to several MiB (up to
/// `net.ipv4.tcp_wmem`'s maximum, 4 MiB by default), and while the peer
/// reads slower than the daemon writes, a table dump fills it. A change made
/// then (a block during a full-table resend) waits behind all of it. Bounded
/// here, the dump's backlog stays in the daemon, where later changes take
/// turns with it (`ironbgpd`'s pump), instead of in a FIFO they cannot
/// pass. Enough to keep the connection busy between two writes of the
/// session's write batch. Only unsent data counts, so it does not cap what
/// is in flight: at 30 ms round-trip time a 3M-route dump took as long as
/// with twice the bound (ADR-022, amendment).
// Only Linux and Android set the option (`bound_unsent`); elsewhere the
// constant is still documented and referenced from docs, so keep it.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(super) const NOTSENT_LOWAT: u32 = 64 * 1024;

/// Bounds the unsent data the kernel may hold for `stream` (see
/// [`NOTSENT_LOWAT`]). A failure costs latency, not correctness, so it is
/// logged and the session goes on.
fn bound_unsent(stream: &TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(e) = socket2::SockRef::from(stream).set_tcp_notsent_lowat(NOTSENT_LOWAT) {
        tracing::warn!(error = %e, "could not bound the unsent data of a BGP connection");
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = stream;
}

/// Turns off Nagle's algorithm (`TCP_NODELAY`) on `stream`. With it on, a
/// lone UPDATE (one block in steady state) waits for the ACK of whatever is
/// still unacknowledged: up to a round trip. At 30 ms round-trip time that
/// was most of the steady-state delay to the wire (p99 27 ms, against
/// 0.6 ms without it). The session already batches its writes
/// (`WriteBatch`), so Nagle has nothing to coalesce. A failure costs
/// latency, not correctness, so it is logged and the session goes on.
fn send_without_delay(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        tracing::warn!(error = %e, "could not turn off Nagle's algorithm on a BGP connection");
    }
}

impl FramedBgpTransport {
    pub(super) fn from_stream(stream: TcpStream) -> Self {
        bound_unsent(&stream);
        send_without_delay(&stream);
        let (r, w) = stream.into_split();
        let mut sink = MessageSink::new(w);
        if ironbgp_sys::UNACKNOWLEDGED_BYTES_SUPPORTED {
            sink.track_acknowledgements();
        }
        Self {
            reader: SocketReader(FramedRead::new(r, BgpCodec::new())),
            writer: SocketWriter(sink),
        }
    }
}

impl BgpTransport for FramedBgpTransport {
    type Reader = SocketReader;
    type Writer = SocketWriter;

    fn into_split(self) -> (SocketReader, SocketWriter) {
        (self.reader, self.writer)
    }
}

/// Lets tests use a `FramedBgpTransport` as the remote end of a connection.
#[cfg(test)]
impl FramedBgpTransport {
    pub(super) async fn send(&mut self, msg: BgpMessage) -> io::Result<()> {
        self.writer.queue(msg)?;
        while self.writer.flush().await?.0 > 0 {}
        Ok(())
    }

    pub(super) async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
        self.reader.recv().await
    }

    /// Shut down the local write half, so that the next write fails.
    pub(super) async fn shutdown_write(&mut self) -> io::Result<()> {
        tokio::io::AsyncWriteExt::shutdown(self.writer.0.io_mut()).await
    }
}

pub(super) struct SocketReader(FramedRead<OwnedReadHalf, BgpCodec>);

impl BgpReader for SocketReader {
    async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
        self.0.next().await
    }

    fn recv_arrived(&mut self) -> Option<Option<Result<BgpMessage, FramingError>>> {
        // Past tokio, which reads only once the reactor has reported the
        // data. The socket is non-blocking.
        let mut scratch = [0_u8; 4096];
        loop {
            let mut buffered = std::mem::take(self.0.read_buffer_mut());
            let decoded = self.0.decoder_mut().decode(&mut buffered);
            *self.0.read_buffer_mut() = buffered;
            if let Some(result) = decoded.transpose() {
                return Some(Some(result));
            }
            let stream: &TcpStream = self.0.get_ref().as_ref();
            match io::Read::read(&mut &*socket2::SockRef::from(stream), &mut scratch) {
                Ok(0) => return Some(None),
                Ok(n) => self.0.read_buffer_mut().extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return None,
                Err(e) => return Some(Some(Err(FramingError::Io(e)))),
            }
        }
    }

    fn set_receive_limit(&mut self, limit: MessageSizeLimit) {
        self.0.decoder_mut().set_receive_limit(limit);
    }

    fn set_asn_width(&mut self, width: AsnWidth) {
        self.0.decoder_mut().set_asn_width(width);
    }

    fn set_peer_type(&mut self, peer_type: PeerType) {
        self.0.decoder_mut().set_peer_type(peer_type);
    }

    fn opened(&self) -> Option<(SocketAddr, SocketAddr, Bytes)> {
        let stream: &TcpStream = self.0.get_ref().as_ref();
        let open = self.0.decoder().received_open()?;
        Some((stream.local_addr().ok()?, stream.peer_addr().ok()?, open))
    }

    async fn discard_until_closed(&mut self) {
        // Raw reads: what the peer sends now is not decoded, and need not be
        // well formed. Cancel safe: a dropped read loses only discarded bytes.
        let mut scratch = [0_u8; 4096];
        while let Ok(1..) = tokio::io::AsyncReadExt::read(self.0.get_mut(), &mut scratch).await {}
    }
}

pub(super) struct SocketWriter(MessageSink<OwnedWriteHalf>);

impl BgpWriter for SocketWriter {
    fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        self.0.queue(msg)
    }

    async fn flush(&mut self) -> io::Result<MessagesWritten> {
        self.0.flush().await
    }

    fn acknowledged(&mut self) -> Option<Acknowledged> {
        if !self.0.is_tracking() {
            return None;
        }
        let stream: &TcpStream = self.0.io().as_ref();
        match ironbgp_sys::unacknowledged_bytes(std::os::fd::AsFd::as_fd(stream)) {
            Ok(bytes) => Some(self.0.acknowledge(bytes)),
            Err(e) => {
                // From here on a written message counts as sent: the timer
                // can then be held off by a full local send buffer, as before
                // ADR-067, but never fires early.
                tracing::warn!(
                    error = %e,
                    "could not read the unacknowledged bytes of a BGP connection; \
                     the SendHoldTimer counts written messages from now on"
                );
                self.0.stop_tracking();
                None
            }
        }
    }

    fn set_asn_width(&mut self, width: AsnWidth) {
        self.0.set_asn_width(width);
    }

    fn sent_open(&self) -> Option<Bytes> {
        self.0.sent_open()
    }

    fn set_send_limit(&mut self, limit: MessageSizeLimit) {
        self.0.set_send_limit(limit);
    }

    fn abort(&mut self) {
        // A zero linger makes close() reset the connection and free the send
        // buffer, instead of retrying it against a closed window.
        let stream: &TcpStream = self.0.io().as_ref();
        if let Err(e) = socket2::SockRef::from(stream).set_linger(Some(std::time::Duration::ZERO)) {
            tracing::debug!(error = %e, "could not set zero linger on a stalled connection");
        }
    }

    fn shut_down(&mut self) {
        let stream: &TcpStream = self.0.io().as_ref();
        if let Err(e) = socket2::SockRef::from(stream).shutdown(std::net::Shutdown::Write) {
            tracing::debug!(error = %e, "could not shut down the sending side of a closing connection");
        }
    }
}

// ── Connection state ─────────────────────────────────────────────────────────

/// Poll `future` once and return its output if it is already ready.
///
/// Runs outside tokio's cooperative budget: an exhausted budget would report a
/// ready socket as pending.
pub(super) fn ready_now<F: Future>(future: F) -> Option<F::Output> {
    tokio::task::unconstrained(future).now_or_never()
}

/// A queued message, as far as the session needs to remember it.
#[derive(PartialEq)]
enum Queued {
    Keepalive,
    RouteRefresh(RouteRefreshMessage),
    Update,
    Other,
}

/// A writer plus what it still has to write.
pub(super) struct Outbound<W> {
    writer: W,
    // Messages queued and not yet written, oldest first.
    waiting: VecDeque<Queued>,
    // Set when a message has been written.
    sent: bool,
    // How many UPDATEs have been. A connection carries one session, so this
    // is that session's count.
    updates_written: UpdatesWritten,
    progress: SendProgress,
}

impl<W: BgpWriter> Outbound<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            waiting: VecDeque::new(),
            sent: false,
            updates_written: UpdatesWritten::default(),
            progress: SendProgress::default(),
        }
    }

    /// See [`BgpWriter::sent_open`].
    fn sent_open(&self) -> Option<Bytes> {
        self.writer.sent_open()
    }

    /// How many UPDATEs this connection has taken in full.
    pub(super) fn updates_written(&self) -> &UpdatesWritten {
        &self.updates_written
    }

    /// Whether the peer still acknowledges what this connection carries.
    pub(super) fn progress(&self) -> &SendProgress {
        &self.progress
    }

    /// Whether queued messages are still waiting to be written.
    pub(super) fn is_flushing(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Buffer `msg`, returning the bytes added. A KEEPALIVE or ROUTE-REFRESH
    /// identical to one still waiting to be written adds nothing: queuing it
    /// would grow the buffer without telling the peer anything. An UPDATE
    /// always is one message more: its place among the UPDATEs is how the
    /// caller knows which have been written ([`UpdatesWritten`]).
    pub(super) fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        let queued = match &msg {
            BgpMessage::Keepalive => Queued::Keepalive,
            BgpMessage::RouteRefresh(rr) => Queued::RouteRefresh(rr.clone()),
            BgpMessage::Update(_) => Queued::Update,
            _ => Queued::Other,
        };
        let repeats = matches!(queued, Queued::Keepalive | Queued::RouteRefresh(_));
        if repeats && self.waiting.contains(&queued) {
            return Ok(0);
        }
        let added = self.writer.queue(msg)?;
        self.waiting.push_back(queued);
        Ok(added)
    }

    /// Write until at least one more message is out. Cancel safe.
    pub(super) async fn flush_some(&mut self) -> io::Result<()> {
        let MessagesWritten(written) = self.writer.flush().await?;
        if written == 0 {
            // The writer holds nothing, so nothing is waiting.
            self.waiting.clear();
        } else {
            let mut updates = 0;
            for message in self.waiting.drain(..written.min(self.waiting.len())) {
                updates += u64::from(message == Queued::Update);
            }
            self.sent = true;
            if updates > 0 {
                self.updates_written.add(updates);
            }
        }
        Ok(())
    }

    /// Write everything queued. Cancel safe.
    pub(super) async fn drain(&mut self) -> io::Result<()> {
        while self.is_flushing() {
            self.flush_some().await?;
        }
        Ok(())
    }

    /// Whether a message was written since the last call.
    pub(super) fn take_sent(&mut self) -> bool {
        std::mem::take(&mut self.sent)
    }

    /// See [`BgpWriter::acknowledged`].
    pub(super) fn acknowledged(&mut self) -> Option<Acknowledged> {
        self.writer.acknowledged()
    }

    /// Write as much as can be written without waiting. `None` if some is left.
    pub(super) fn try_flush(&mut self) -> Option<io::Result<()>> {
        ready_now(self.drain())
    }

    pub(super) fn set_asn_width(&mut self, width: AsnWidth) {
        self.writer.set_asn_width(width);
    }

    pub(super) fn set_send_limit(&mut self, limit: MessageSizeLimit) {
        self.writer.set_send_limit(limit);
    }

    pub(super) fn abort(&mut self) {
        self.writer.abort();
    }

    pub(super) fn shut_down(&mut self) {
        self.writer.shut_down();
    }
}

/// One connection.
pub(super) struct Link<T: BgpTransport> {
    pub(super) reader: T::Reader,
    pub(super) out: Outbound<T::Writer>,
}

impl<T: BgpTransport> Link<T> {
    pub(super) fn new(transport: T) -> Self {
        let (reader, writer) = transport.into_split();
        Self {
            reader,
            out: Outbound::new(writer),
        }
    }

    /// What identifies this connection to an observer, once both OPENs have
    /// been exchanged on it. `None` if the transport does not keep them.
    pub(super) fn record(&self) -> Option<ConnectionRecord> {
        let sent_open = self.out.sent_open();
        let (local, remote, received_open) = self.reader.opened()?;
        Some(ConnectionRecord {
            local,
            remote,
            sent_open: sent_open?,
            received_open,
        })
    }

    /// Take a closing connection one step: write what is still queued, then
    /// end the sending direction and read until the peer ends its own, so
    /// that the connection can be dropped with nothing unread (see
    /// [`BgpReader::discard_until_closed`]). Cancel safe.
    pub(super) async fn close_step(&mut self) -> CloseStep {
        if self.out.is_flushing() {
            let written = self.out.drain().await;
            if written.is_ok() {
                self.out.shut_down();
            }
            CloseStep::Written(written)
        } else {
            self.reader.discard_until_closed().await;
            CloseStep::Ended
        }
    }
}

/// What [`Link::close_step`] did.
pub(super) enum CloseStep {
    /// Wrote everything queued, or failed to. Once written, the sending
    /// direction is shut down and the connection waits for the peer.
    Written(io::Result<()>),
    /// The peer ended the connection: it can be dropped.
    Ended,
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod notsent_tests {
    use super::*;

    /// Every BGP connection, dialled or accepted, keeps at most
    /// [`NOTSENT_LOWAT`] unsent bytes in the kernel, so that a change made
    /// during a table dump is not queued behind megabytes of it.
    #[tokio::test]
    async fn a_connection_bounds_its_unsent_data() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (dialled, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        for stream in [dialled.unwrap(), accepted.unwrap().0] {
            let transport = FramedBgpTransport::from_stream(stream);
            let (_reader, writer) = transport.into_split();
            let stream: &TcpStream = writer.0.io().as_ref();
            assert_eq!(
                socket2::SockRef::from(stream).tcp_notsent_lowat().unwrap(),
                NOTSENT_LOWAT
            );
        }
    }

    /// Every BGP connection, dialled or accepted, sends a lone UPDATE at once
    /// rather than waiting for the ACK of earlier data (Nagle's algorithm).
    #[tokio::test]
    async fn a_connection_sends_without_delay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (dialled, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        for stream in [dialled.unwrap(), accepted.unwrap().0] {
            let transport = FramedBgpTransport::from_stream(stream);
            let (_reader, writer) = transport.into_split();
            let stream: &TcpStream = writer.0.io().as_ref();
            assert!(stream.nodelay().unwrap());
        }
    }
}
