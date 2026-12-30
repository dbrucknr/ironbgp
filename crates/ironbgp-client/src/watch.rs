//! The watch streams: each message converted, and nothing after a failure.

use futures::{Stream, StreamExt, stream};

use crate::{
    BoxStream,
    error::{ClientError, ConvertError},
    proto,
    types::{DaemonInstanceId, PeerEvent, RouteEvent},
};

/// A message of a watch stream.
pub(crate) trait Message: Sized {
    /// What it is converted to.
    type Event: TryFrom<Self, Error = ConvertError> + Send + 'static;

    /// The event for the process the message names, if it names one. The
    /// schema has it on the first message only.
    fn take_instance(&mut self) -> Option<Self::Event>;
}

impl Message for proto::RouteEvent {
    type Event = RouteEvent;

    fn take_instance(&mut self) -> Option<RouteEvent> {
        instance(&mut self.daemon_instance_id).map(RouteEvent::Instance)
    }
}

impl Message for proto::PeerEvent {
    type Event = PeerEvent;

    fn take_instance(&mut self) -> Option<PeerEvent> {
        instance(&mut self.daemon_instance_id).map(PeerEvent::Instance)
    }
}

fn instance(id: &mut String) -> Option<DaemonInstanceId> {
    (!id.is_empty()).then(|| DaemonInstanceId(std::mem::take(id)))
}

/// Converts each message of a watch stream, and ends the stream after the
/// first error. A message that names the daemon process gives that event
/// first, then its own.
///
/// A watch stream is a snapshot and then changes to it. A change that cannot be
/// read leaves whoever applies them with a view that is wrong from then on, so
/// nothing may follow it as if nothing had happened. Ending the stream also
/// drops the connection's side of it.
pub(crate) fn until_first_error<M, S>(messages: S) -> BoxStream<M::Event>
where
    S: Stream<Item = Result<M, tonic::Status>> + Send + 'static,
    M: Message + Send + 'static,
{
    // A message whose process was given, and which is still to be converted.
    let open = Some((Box::pin(messages), None));
    let events = stream::unfold(open, |open| async move {
        let (mut messages, held) = open?;
        let message: Result<M, ClientError> = match held {
            Some(message) => Ok(message),
            None => messages.next().await?.map_err(ClientError::from),
        };
        let item = match message {
            Ok(mut message) => {
                if let Some(instance) = message.take_instance() {
                    return Some((Ok(instance), Some((messages, Some(message)))));
                }
                M::Event::try_from(message).map_err(ClientError::from)
            }
            Err(e) => Err(e),
        };
        let open = item.is_ok().then_some((messages, None));
        Some((item, open))
    });
    // `Unfold` panics if polled after it has ended; a `select!` loop does that.
    Box::pin(events.fuse())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    pub(crate) struct Even(u32);

    impl TryFrom<u32> for Even {
        type Error = ConvertError;

        fn try_from(n: u32) -> Result<Self, Self::Error> {
            if n.is_multiple_of(2) {
                Ok(Self(n))
            } else {
                Err(ConvertError::UnknownEnumValue("Even", 1))
            }
        }
    }

    impl Message for u32 {
        type Event = Even;

        fn take_instance(&mut self) -> Option<Even> {
            None
        }
    }

    fn end_initial(instance: &str) -> proto::RouteEvent {
        proto::RouteEvent {
            r#type: proto::RouteEventType::EndInitial as i32,
            daemon_instance_id: instance.to_owned(),
            ..Default::default()
        }
    }

    fn one() -> DaemonInstanceId {
        DaemonInstanceId("one".to_owned())
    }

    /// The process comes before the event it arrived with, even where that is
    /// the only event there is (an empty table), and once.
    #[tokio::test]
    async fn the_process_comes_first() {
        let messages = vec![Ok(end_initial("one")), Ok(end_initial(""))];
        let events = until_first_error::<proto::RouteEvent, _>(stream::iter(messages));
        let events: Vec<_> = events.map(Result::unwrap).collect().await;
        assert_eq!(
            events,
            [
                RouteEvent::Instance(one()),
                RouteEvent::EndInitial,
                RouteEvent::EndInitial,
            ]
        );
        let message = proto::PeerEvent {
            r#type: proto::PeerEventType::EndInitial as i32,
            daemon_instance_id: "one".to_owned(),
            ..Default::default()
        };
        let events = until_first_error::<proto::PeerEvent, _>(stream::iter([Ok(message)]));
        let events: Vec<_> = events.map(Result::unwrap).collect().await;
        assert_eq!(events, [PeerEvent::Instance(one()), PeerEvent::EndInitial]);
    }

    /// An older daemon names no process: no event is made up for it.
    #[tokio::test]
    async fn a_stream_that_names_no_process_gives_no_such_event() {
        let events = until_first_error::<proto::RouteEvent, _>(stream::iter([Ok(end_initial(""))]));
        let events: Vec<_> = events.map(Result::unwrap).collect().await;
        assert_eq!(events, [RouteEvent::EndInitial]);
    }

    /// The process is known even if its event cannot be read, and the stream
    /// still ends there.
    #[tokio::test]
    async fn an_unreadable_first_event_still_ends_the_stream() {
        let mut unreadable = end_initial("one");
        unreadable.r#type = 99;
        let messages = stream::iter([Ok(unreadable), Ok(end_initial(""))]);
        let events: Vec<_> = until_first_error::<proto::RouteEvent, _>(messages)
            .collect()
            .await;
        assert!(
            matches!(
                &events[..],
                [Ok(RouteEvent::Instance(id)), Err(ClientError::Convert(_))] if *id == one()
            ),
            "{events:?}"
        );
    }

    /// A reader in a `select!` loop polls a finished stream again. That must
    /// answer `None`, not panic.
    #[tokio::test]
    async fn a_finished_stream_can_be_polled_again() {
        for messages in [vec![Err(tonic::Status::unavailable("gone"))], vec![]] {
            let mut events = until_first_error::<u32, _>(stream::iter(messages));
            while events.next().await.is_some() {}
            for _ in 0..3 {
                assert!(events.next().await.is_none());
            }
        }
    }

    /// The messages, from a source that then stays open: ending must not wait
    /// for it.
    fn then_pending(
        messages: Vec<Result<u32, tonic::Status>>,
    ) -> impl Stream<Item = Result<u32, tonic::Status>> {
        stream::iter(messages).chain(stream::pending())
    }

    async fn drain(messages: Vec<Result<u32, tonic::Status>>) -> Vec<Result<Even, ClientError>> {
        let events = until_first_error::<u32, _>(then_pending(messages)).collect();
        tokio::time::timeout(std::time::Duration::from_secs(5), events)
            .await
            .expect("the stream ends at its first error")
    }

    #[tokio::test]
    async fn a_conversion_error_ends_the_stream() {
        let items = drain(vec![Ok(2), Ok(3), Ok(4)]).await;
        assert!(
            matches!(items[..], [Ok(Even(2)), Err(ClientError::Convert(_))]),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn a_status_ends_the_stream() {
        let items = drain(vec![Err(tonic::Status::data_loss("behind")), Ok(4)]).await;
        assert!(
            matches!(&items[..], [Err(ClientError::Rpc(s))] if s.code() == tonic::Code::DataLoss),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn a_source_that_ends_ends_the_stream() {
        let events = until_first_error::<u32, _>(stream::iter([Ok(2)]));
        let items: Vec<_> = events.collect().await;
        assert!(matches!(items[..], [Ok(Even(2))]), "{items:?}");
    }
}
