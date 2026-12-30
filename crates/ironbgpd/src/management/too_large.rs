//! The server layer that counts requests refused for their size.
//!
//! tonic refuses a request larger than a service's `max_decoding_message_size`
//! (`grpc::MAX_REQUEST_BYTES`) while decoding it, before the method runs, with
//! `OUT_OF_RANGE`, and answers with the status in the response headers. The
//! only methods that return `OUT_OF_RANGE` themselves are the urgent batches,
//! for more entries than one may have (`grpc::URGENT_ENTRIES`). So that status
//! in the headers is a refusal for size, and is counted here: each bound
//! shows when it is reached (ENGINEERING_PRINCIPLES.md, "Let work flow through
//! bounded stages").

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tonic::{Code, body::Body};
use tower_layer::Layer;
use tower_service::Service;

use crate::supervision::log_limit::LogLimit;

/// Counts `OUT_OF_RANGE` answers by method in
/// `ironbgpd_grpc_requests_too_large_total`, and logs them within one
/// [`LogLimit`]: a client can repeat them at will (#651).
#[derive(Clone, Default)]
pub(crate) struct CountTooLarge(Arc<LogLimit>);

impl<S> Layer<S> for CountTooLarge {
    type Service = Counted<S>;

    fn layer(&self, inner: S) -> Counted<S> {
        Counted {
            inner,
            log: Arc::clone(&self.0),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Counted<S> {
    inner: S,
    log: Arc<LogLimit>,
}

/// Whether `response` is a refusal for size: a gRPC status of `OUT_OF_RANGE`
/// in the headers, which is where tonic puts one sent before any message.
fn is_too_large(response: &http::Response<Body>) -> bool {
    response
        .headers()
        .get("grpc-status")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i32>().ok())
        .is_some_and(|code| Code::from_i32(code) == Code::OutOfRange)
}

impl<S, B> Service<http::Request<B>> for Counted<S>
where
    S: Service<http::Request<B>, Response = http::Response<Body>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let method = request.uri().path().to_owned();
        let response = self.inner.call(request);
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            let response = response.await?;
            if is_too_large(&response) {
                if let Some(refused) = log.event() {
                    tracing::warn!(
                        %method,
                        limit = crate::grpc::MAX_REQUEST_BYTES,
                        refused,
                        "management request refused: larger than the daemon takes; nothing was \
                         applied"
                    );
                } else {
                    // As many as a client sends: DEBUG (ADR-079).
                    tracing::debug!(%method, "management request refused: too large");
                }
                crate::metrics::on_grpc_request_too_large(&method);
            }
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use futures::future::{Ready, ready};
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use tonic::Status;

    use super::*;
    use crate::daemon::mutants::{Mutant, activate};

    /// Answers every request with `status`, as tonic would before any message.
    #[derive(Clone)]
    struct Answers(Code);

    impl Service<http::Request<()>> for Answers {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = Ready<Result<Self::Response, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Request<()>) -> Self::Future {
            ready(Ok(Status::new(self.0, "answer").into_http()))
        }
    }

    /// The counter's value for `method` after one request answered with `code`.
    fn counted(code: Code, method: &str) -> Option<DebugValue> {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let mut service = CountTooLarge::default().layer(Answers(code));
            let request = http::Request::builder().uri(method).body(()).unwrap();
            futures::executor::block_on(service.call(request)).unwrap();
        });
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, ..)| {
                key.key().name() == "ironbgpd_grpc_requests_too_large_total"
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == "method" && l.value() == method)
            })
            .map(|(.., value)| value)
    }

    #[test]
    fn a_refusal_for_size_is_counted_by_method() {
        let method = "/ironbgp.v1.OriginationService/OriginateRoutes";
        assert_eq!(
            counted(Code::OutOfRange, method),
            Some(DebugValue::Counter(1))
        );
    }

    #[test]
    fn other_answers_are_not_counted() {
        let method = "/ironbgp.v1.OriginationService/OriginateRoutes";
        for code in [
            Code::Ok,
            Code::InvalidArgument,
            Code::ResourceExhausted,
            Code::FailedPrecondition,
            Code::Unavailable,
        ] {
            assert_eq!(counted(code, method), None, "{code:?}");
        }
    }

    /// Requests that keep being too large: every one counted, one line at
    /// once, and one for each interval with how many there were (#651).
    #[tokio::test(start_paused = true)]
    async fn repeated_refusals_are_counted_and_their_lines_bounded() {
        let method = "/ironbgp.v1.OriginationService/OriginateRoutes";
        let flood = |layer: CountTooLarge, requests: usize| async move {
            let mut service = layer.layer(Answers(Code::OutOfRange));
            for _ in 0..requests {
                let request = http::Request::builder().uri(method).body(()).unwrap();
                service.call(request).await.unwrap();
            }
        };
        let (captured, _guard) = crate::log_capture::capture_all();
        // One for each connection, as the server clones it.
        let layer = CountTooLarge::default();
        flood(layer.clone(), 500).await;
        flood(layer.clone(), 500).await;
        tokio::time::advance(LogLimit::INTERVAL).await;
        flood(layer, 1).await;
        let message =
            "management request refused: larger than the daemon takes; nothing was applied";
        let lines = captured.with_message(message);
        let refused: Vec<_> = lines.iter().map(|l| l.field("refused").unwrap()).collect();
        assert_eq!(refused, ["1", "1000"]);
        assert_eq!(lines[0].field("method"), Some(method));

        let _mutant = activate(Mutant::LinesUnbounded);
        flood(CountTooLarge::default(), 20).await;
        assert_eq!(captured.with_message(message).len(), 22);
    }
}
