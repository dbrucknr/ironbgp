//! The watch streams: each message converted, and nothing after a failure.

use futures::{Stream, StreamExt, stream};

use crate::{BoxStream, error::ClientError, error::ConvertError};

/// Converts each message of a watch stream, and ends the stream after the
/// first error.
///
/// A watch stream is a snapshot and then changes to it. A change that cannot be
/// read leaves whoever applies them with a view that is wrong from then on, so
/// nothing may follow it as if nothing had happened. Ending the stream also
/// drops the connection's side of it.
pub(crate) fn until_first_error<W, E, S>(messages: S) -> BoxStream<E>
where
    S: Stream<Item = Result<W, tonic::Status>> + Send + 'static,
    E: TryFrom<W, Error = ConvertError> + Send + 'static,
{
    let open = Some(Box::pin(messages));
    let events = stream::unfold(open, |open| async move {
        let mut messages = open?;
        let item: Result<E, ClientError> = match messages.next().await? {
            Ok(message) => E::try_from(message).map_err(ClientError::from),
            Err(status) => Err(status.into()),
        };
        let open = item.is_ok().then_some(messages);
        Some((item, open))
    });
    // `Unfold` panics if polled after it has ended; a `select!` loop does that.
    Box::pin(events.fuse())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Even(u32);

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

    /// A reader in a `select!` loop polls a finished stream again. That must
    /// answer `None`, not panic.
    #[tokio::test]
    async fn a_finished_stream_can_be_polled_again() {
        for messages in [vec![Err(tonic::Status::unavailable("gone"))], vec![]] {
            let mut events = until_first_error::<u32, Even, _>(stream::iter(messages));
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
        let events = until_first_error::<u32, Even, _>(then_pending(messages)).collect();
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
        let events = until_first_error::<u32, Even, _>(stream::iter([Ok(2)]));
        let items: Vec<_> = events.collect().await;
        assert!(matches!(items[..], [Ok(Even(2))]), "{items:?}");
    }
}
