//! Encoded messages on their way into a byte stream, and where each one ends.
//!
//! RFC 9687 §4.3 restarts the `SendHoldTimer` "[e]ach time the local system
//! sends a BGP message". A stream takes bytes, in pieces of any size, so the
//! boundaries have to be kept here: a message is sent when its last byte has
//! been written, and bytes of an unfinished one are not.
//!
//! Written is not yet sent, though. RFC 9687 §4.1 drops the connection when
//! "no BGP messages can be transmitted to its peer", and §3's example is a
//! zero receive window, behind which a local socket keeps accepting small
//! writes for a long time. So the sink also remembers where each written
//! message ends in the byte stream, and, told how many written bytes the
//! peer's TCP has not acknowledged, reports the messages it has (ADR-067).

use std::collections::VecDeque;
use std::io;

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::codec::Encoder;

use super::link::{Acknowledged, MessagesWritten};
use crate::framing::BgpCodec;
use crate::message::{AsnWidth, BgpMessage, MessageSizeLimit};

/// The write buffer of one byte stream.
pub(super) struct MessageSink<W> {
    io: W,
    // A separate codec instance from the reader's: it must be told the ASN
    // width too, or the outbound side would keep encoding four-octet ASNs to an
    // OLD peer.
    codec: BgpCodec,
    buf: BytesMut,
    // Bytes of each queued message still in `buf`, oldest first.
    unwritten: VecDeque<usize>,
    // Bytes written to `io` so far.
    written: u64,
    // Where each written message not yet known to be acknowledged ends, as
    // an offset in the stream, oldest first. Only kept while `tracking`, and
    // pruned by every call to `acknowledge`: the session calls it after each
    // write, so it holds at most the messages the kernel still holds.
    unacknowledged: VecDeque<u64>,
    tracking: bool,
}

impl<W: AsyncWrite + Unpin + Send> MessageSink<W> {
    pub(super) fn new(io: W) -> Self {
        Self {
            io,
            codec: BgpCodec::new(),
            buf: BytesMut::new(),
            unwritten: VecDeque::new(),
            written: 0,
            unacknowledged: VecDeque::new(),
            tracking: false,
        }
    }

    /// Remember where written messages end, for [`Self::acknowledge`]. Only
    /// for a writer whose caller will call it after every write.
    pub(super) fn track_acknowledgements(&mut self) {
        self.tracking = true;
    }

    /// Stop remembering, and forget what was kept.
    pub(super) fn stop_tracking(&mut self) {
        self.tracking = false;
        self.unacknowledged = VecDeque::new();
    }

    pub(super) fn is_tracking(&self) -> bool {
        self.tracking
    }

    /// The peer has acknowledged all but the last `unacknowledged_bytes` of
    /// what was written: count the messages that this finished since the
    /// last call. A message counts once its last byte is acknowledged.
    pub(super) fn acknowledge(&mut self, unacknowledged_bytes: usize) -> Acknowledged {
        let acknowledged = self
            .written
            .saturating_sub(u64::try_from(unacknowledged_bytes).unwrap_or(u64::MAX));
        let mut newly = 0;
        while self
            .unacknowledged
            .front()
            .is_some_and(|&end| end <= acknowledged)
        {
            self.unacknowledged.pop_front();
            newly += 1;
        }
        Acknowledged {
            newly,
            outstanding: !self.unacknowledged.is_empty() || !self.unwritten.is_empty(),
        }
    }

    pub(super) fn io(&self) -> &W {
        &self.io
    }

    #[cfg(test)]
    pub(super) fn io_mut(&mut self) -> &mut W {
        &mut self.io
    }

    pub(super) fn set_asn_width(&mut self, width: AsnWidth) {
        self.codec.set_asn_width(width);
    }

    /// See [`super::BgpWriter::sent_open`].
    pub(super) fn sent_open(&self) -> Option<Bytes> {
        self.codec.sent_open()
    }

    pub(super) fn set_send_limit(&mut self, limit: MessageSizeLimit) {
        self.codec.set_send_limit(limit);
    }

    /// See [`super::BgpWriter::queue`].
    pub(super) fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
        let before = self.buf.len();
        // The lab judge's negative controls: the same UPDATE twice, or a
        // KEEPALIVE in place of a withdrawal (`crate::lab_mutant`). A
        // duplicate is accounted for as part of its original, since the
        // caller counts one message for each call.
        #[cfg(feature = "lab-mutants")]
        let msg = {
            let mut out = crate::lab_mutant::apply(msg);
            let last = out.pop().expect("apply returns at least one message");
            for extra in out {
                self.codec.encode(extra, &mut self.buf)?;
            }
            last
        };
        self.codec.encode(msg, &mut self.buf)?;
        let added = self.buf.len() - before;
        self.unwritten.push_back(added);
        Ok(added)
    }

    /// See [`super::BgpWriter::flush`].
    pub(super) async fn flush(&mut self) -> io::Result<MessagesWritten> {
        while self.buf.has_remaining() {
            // `write_buf` is cancel safe: it has either written and advanced
            // `buf`, or written nothing. Nothing is awaited between its return
            // and the accounting, so that cannot be skipped either.
            let written = self.io.write_buf(&mut self.buf).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let whole = self.complete(written);
            if whole > 0 {
                return Ok(MessagesWritten(whole));
            }
        }
        Ok(MessagesWritten(0))
    }

    /// Account for `written` bytes: how many messages they finished.
    fn complete(&mut self, mut written: usize) -> usize {
        let mut whole = 0;
        while let Some(left) = self.unwritten.front_mut() {
            if written < *left {
                *left -= written;
                self.written += written as u64;
                break;
            }
            written -= *left;
            self.written += *left as u64;
            self.unwritten.pop_front();
            if self.tracking {
                self.unacknowledged.push_back(self.written);
            }
            whole += 1;
        }
        whole
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures::FutureExt;
    use proptest::prelude::*;

    use super::*;
    use crate::message::{CeaseError, NotificationError, NotificationMessage, RouteRefreshMessage};
    use ironbgp_types::AfiSafi;

    /// A stream that takes `room` more bytes and then blocks. Nothing wakes a
    /// blocked write, so tests poll the sink once and look.
    #[derive(Default)]
    struct Window {
        taken: Vec<u8>,
        room: usize,
    }

    impl AsyncWrite for Window {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            let n = data.len().min(self.room);
            if n == 0 {
                return Poll::Pending;
            }
            self.room -= n;
            self.taken.extend_from_slice(&data[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Open the window by `bytes` and write what fits: how many messages that
    /// finished, over as many calls as the sink takes to report them.
    fn open(sink: &mut MessageSink<Window>, bytes: usize) -> usize {
        sink.io_mut().room += bytes;
        let mut whole = 0;
        loop {
            match sink.flush().now_or_never() {
                Some(Ok(MessagesWritten(0))) | None => return whole,
                Some(Ok(MessagesWritten(n))) => whole += n,
                Some(Err(e)) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn a_message_is_reported_when_its_last_byte_is_written() {
        let mut sink = MessageSink::new(Window::default());
        let first = sink.queue(BgpMessage::Keepalive).unwrap();
        let second = sink.queue(BgpMessage::Keepalive).unwrap();

        assert_eq!(open(&mut sink, first - 1), 0);
        assert_eq!(open(&mut sink, 1), 1);
        assert_eq!(open(&mut sink, second - 1), 0);
        assert_eq!(open(&mut sink, 1), 1);
    }

    #[test]
    fn a_message_queued_behind_a_partly_written_one_keeps_both_boundaries() {
        let mut sink = MessageSink::new(Window::default());
        let first = sink.queue(BgpMessage::Keepalive).unwrap();
        assert_eq!(open(&mut sink, first / 2), 0);

        let refresh = RouteRefreshMessage::new(AfiSafi::IPV4_UNICAST);
        let second = sink.queue(BgpMessage::RouteRefresh(refresh)).unwrap();
        assert_eq!(open(&mut sink, first - first / 2 + second - 1), 1);
        assert_eq!(open(&mut sink, 1), 1);
    }

    /// The report must not wait for the rest of the buffer.
    #[test]
    fn flush_resolves_once_a_message_is_out_with_more_still_blocked() {
        let mut sink = MessageSink::new(Window::default());
        let first = sink.queue(BgpMessage::Keepalive).unwrap();
        sink.queue(BgpMessage::Keepalive).unwrap();
        sink.io_mut().room = first + 1;

        let report = sink.flush().now_or_never().map(Result::unwrap);
        assert_eq!(report, Some(MessagesWritten(1)));
        assert!(sink.flush().now_or_never().is_none());
    }

    /// `BgpWriter::flush`: "Zero means that nothing is queued." A write that
    /// finishes no message, with the rest of it still queued, leaves the
    /// flush pending: resolving with zero would tell the session its
    /// queue is empty (`Outbound::flush_some` then forgets what is waiting).
    #[test]
    fn a_write_that_finishes_no_message_does_not_resolve_the_flush() {
        let mut sink = MessageSink::new(Window::default());
        let first = sink.queue(BgpMessage::Keepalive).unwrap();
        sink.io_mut().room = first - 1;
        assert!(sink.flush().now_or_never().is_none());
        assert_eq!(
            sink.io_mut().taken.len(),
            first - 1,
            "the bytes were written"
        );

        sink.io_mut().room = 1;
        assert_eq!(
            sink.flush().now_or_never().map(Result::unwrap),
            Some(MessagesWritten(1))
        );
        assert_eq!(
            sink.flush().now_or_never().map(Result::unwrap),
            Some(MessagesWritten(0)),
            "nothing is queued now"
        );
    }

    /// The fallback when the unacknowledged byte count cannot be read
    /// (`SocketWriter::acknowledged`): once tracking stops, the sink says so
    /// and keeps no message ends, so a written message counts as sent.
    #[test]
    fn a_sink_that_stops_tracking_says_so_and_forgets_the_message_ends() {
        let mut sink = MessageSink::new(Window::default());
        assert!(!sink.is_tracking());
        sink.track_acknowledgements();
        assert!(sink.is_tracking());
        sink.queue(BgpMessage::Keepalive).unwrap();
        assert_eq!(open(&mut sink, 19), 1);
        assert_eq!(sink.unacknowledged.len(), 1, "precondition: an end is kept");

        sink.stop_tracking();
        assert!(!sink.is_tracking());
        assert!(sink.unacknowledged.is_empty());
    }

    fn arbitrary_message() -> impl Strategy<Value = BgpMessage> {
        prop_oneof![
            Just(BgpMessage::Keepalive),
            Just(BgpMessage::RouteRefresh(RouteRefreshMessage::new(
                AfiSafi::IPV4_UNICAST
            ))),
            proptest::collection::vec(any::<u8>(), 0..200).prop_map(|data| {
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
                    data,
                })
            }),
        ]
    }

    /// Queue a message, or let the stream take some bytes.
    #[derive(Debug, Clone)]
    enum Step {
        Queue(BgpMessage),
        Open(usize),
    }

    fn arbitrary_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            arbitrary_message().prop_map(Step::Queue),
            (1usize..300).prop_map(Step::Open),
        ]
    }

    proptest! {
        /// Whatever the sizes of the messages and of the writes, and however
        /// queuing interleaves with writing: the stream receives the messages'
        /// bytes in order, and the number reported so far is always the number
        /// whose last byte it has.
        #[test]
        fn prop_reported_messages_are_exactly_those_fully_written(
            steps in proptest::collection::vec(arbitrary_step(), 1..60),
        ) {
            let mut sink = MessageSink::new(Window::default());
            let mut expected = Vec::new();
            let mut ends = Vec::new();
            let mut reported = 0;
            for step in steps.into_iter().chain([Step::Open(usize::MAX / 2)]) {
                match step {
                    Step::Queue(msg) => {
                        expected.extend_from_slice(&msg.encode());
                        ends.push(expected.len());
                        sink.queue(msg).unwrap();
                    }
                    Step::Open(bytes) => {
                        // Room left over from before is replaced, not added to.
                        sink.io_mut().room = 0;
                        reported += open(&mut sink, bytes);
                    }
                }
                let taken = &sink.io().taken;
                prop_assert_eq!(taken.as_slice(), &expected[..taken.len()]);
                let whole = ends.iter().filter(|&&end| end <= taken.len()).count();
                prop_assert_eq!(reported, whole);
            }
            prop_assert_eq!(reported, ends.len());
        }

        /// The same interleavings, with the peer acknowledging some of what
        /// was written in between (ADR-067). The model is independent of the
        /// sink: the stream's bytes, the message ends within it, and an
        /// acknowledged prefix. Messages reported acknowledged so far are
        /// exactly those whose last byte is in that prefix, and while any
        /// message is unacknowledged or unwritten, something is outstanding.
        #[test]
        fn prop_acknowledged_messages_are_exactly_those_whose_last_byte_is(
            steps in proptest::collection::vec(
                prop_oneof![
                    arbitrary_step().prop_map(Some),
                    (0usize..400).prop_map(|_| None),
                ],
                1..80,
            ),
            ack_fractions in proptest::collection::vec(0.0f64..=1.0, 80),
        ) {
            let mut sink = MessageSink::new(Window::default());
            sink.track_acknowledgements();
            let mut ends = Vec::new();
            let mut stream_len = 0;
            let mut acked = 0usize;
            let mut reported = 0;
            for (step, fraction) in steps.into_iter().zip(ack_fractions) {
                match step {
                    Some(Step::Queue(msg)) => {
                        stream_len += msg.encode().len();
                        ends.push(stream_len);
                        sink.queue(msg).unwrap();
                    }
                    Some(Step::Open(bytes)) => {
                        sink.io_mut().room = 0;
                        open(&mut sink, bytes);
                    }
                    None => {
                        // The peer acknowledges part of what it has not yet.
                        let taken = sink.io().taken.len();
                        #[allow(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            clippy::cast_precision_loss
                        )]
                        let more = ((taken - acked) as f64 * fraction) as usize;
                        acked += more;
                        let ack = sink.acknowledge(taken - acked);
                        reported += ack.newly;
                        let whole = ends.iter().filter(|&&end| end <= acked).count();
                        prop_assert_eq!(reported, whole);
                        prop_assert_eq!(ack.outstanding, whole < ends.len());
                    }
                }
            }
        }
    }

    /// A sink that is not tracking keeps no message ends, however much it
    /// writes, and reports nothing acknowledged.
    #[test]
    fn an_untracked_sink_keeps_no_message_ends() {
        let mut sink = MessageSink::new(Window::default());
        for _ in 0..100 {
            sink.queue(BgpMessage::Keepalive).unwrap();
        }
        assert_eq!(open(&mut sink, 100 * 19), 100);
        assert!(sink.unacknowledged.is_empty());
        assert_eq!(sink.acknowledge(0).newly, 0);
    }
}
