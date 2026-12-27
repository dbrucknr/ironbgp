//! How many management requests are worked on at once (ADR-096, #624).
//!
//! A request holds memory from its first byte: its message of up to 4 MiB as
//! it arrives, then what it is decoded into, about ten times that for a batch
//! (an estimate from the code). [`Lane`]s bound how many do so at once.
//!
//! Past a lane's limit a request is **refused** with `ABORTED`. Its message is
//! thrown away as it arrives and never decoded, so nothing of it was applied
//! and it can be sent again as it is. It is not made to wait for a place: a
//! waiting request's message would fill its connection's flow-control window,
//! and a withdrawal sent on the same connection could then not arrive. The
//! message is not simply left unread either (see [`discard`]).
//! `ABORTED` from this API always means
//! "nothing was applied; send it again" (`GetExportStatus` uses it so too).
//! `RESOURCE_EXHAUSTED` is the limit on originated routes (ADR-093), which
//! sending again does not cure, and `UNAVAILABLE` can be a batch stopped part
//! way.
//!
//! # A withdrawal is never refused for an origination
//!
//! - Withdrawals have lanes of their own, so no other kind of request takes
//!   their places.
//! - All the other lanes together have fewer places than one connection has
//!   streams ([`MAX_STREAMS`], checked when this is compiled), and a refused
//!   request gives its stream back when its message has arrived, or after
//!   [`DISCARD_TIMEOUT`]. So other requests can never hold every stream of a
//!   connection for longer than that, and a withdrawal sent on a connection
//!   busy with originations has at least [`WITHDRAWAL_STREAMS`] to use.
//! - Once both are running, the state lock is what they share, and a
//!   withdrawal waits for one hold of a batch (ADR-064).
//!
//! # An urgent batch is not refused for an ordinary one
//!
//! The urgent calls (#789, ADR-122) have lanes of their own, so ordinary
//! batches at their limit do not keep them out. An urgent withdrawal is a
//! withdrawal in every rule here.
//!
//! # How long a place is held
//!
//! Until the last octet of the response has been written to the connection, or
//! the caller is gone. A client that leaves its flow-control window shut keeps
//! the stream open and the response in the daemon's memory, so the response's
//! own data holds the place ([`Held`]). A withdrawal's place is given back as
//! soon as it is answered: its response is a few octets, and a client that
//! stops reading must not use up the places of everybody's withdrawals.
//!
//! Parsing a batch goes on after its caller has gone (a blocking task cannot
//! be stopped), so it keeps the place itself ([`InProgress`]). A request whose
//! message stops arriving would hold its place for ever, so the message has
//! [`ARRIVAL_TIMEOUT`] to arrive.

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use http_body::{Frame, SizeHint};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Sleep,
};
use tonic::{Status, body::Body, codegen::Bytes};
use tower_layer::Layer;
use tower_service::Service;

use super::access::{RpcAccess, required_access};
use crate::supervision::log_limit::LogLimit;

/// Streams a client may have open on one connection (RFC 9113 §5.1.2). A
/// client waits for one of its own to end before it opens more.
pub(crate) const MAX_STREAMS: u32 = 200;

/// Streams of a connection that requests other than withdrawals cannot hold.
const WITHDRAWAL_STREAMS: usize = 32;

/// The one RPC whose client sends a stream of messages.
const REFLECTION: &str = "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";

/// How long a request's message may take to arrive: 4 MiB at 70 kB/s.
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a refusal waits for the message of the request it refuses. The
/// message of a single change comes right behind its headers, unless the
/// segment that carries it was lost: then after a retransmission timeout, which
/// is commonly 200 ms and SHOULD be at least 1 s (RFC 6298 §2.4).
///
/// Nothing else on the connection pays for a wait that a loss causes: what was
/// sent behind the message cannot arrive before it does. Only a client that
/// itself holds messages back has streams that wait this long.
pub(crate) const DISCARD_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(test)]
thread_local! {
    /// Stands in for [`DISCARD_TIMEOUT`], so that how a busy machine schedules
    /// a test does not decide its verdict.
    pub(crate) static DISCARD_TIMEOUT_IN_TEST: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn discard_timeout() -> Duration {
    #[cfg(test)]
    {
        DISCARD_TIMEOUT_IN_TEST.get().unwrap_or(DISCARD_TIMEOUT)
    }
    #[cfg(not(test))]
    {
        DISCARD_TIMEOUT
    }
}

/// How much of a refused request's message is thrown away before the refusal
/// is sent. More than a single change has; a larger message is a batch, which
/// need not be received to be refused.
const DISCARD_AT_MOST: usize = 16 << 10;

/// Reads the message of a request that is refused, and drops it.
///
/// If the refusal went out first, the message would arrive on a stream that
/// nobody reads any more. The HTTP/2 library (h2, from 0.4.16) charges each
/// small DATA frame that does so to the connection, never gives that back, and
/// closes the connection when the sum passes a limit: after some 2,300 refused
/// changes, with every other call on it (`too_many_data_frames`). A frame that
/// is read here is given back. One that comes after [`DISCARD_TIMEOUT`] is not:
/// a client that is refused thousands of times on one connection and is that
/// late each time still loses it.
async fn discard(mut body: Body) {
    let mut seen = 0;
    let all = async {
        while seen < DISCARD_AT_MOST
            && let Some(Ok(frame)) =
                poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut body), cx)).await
        {
            seen += frame.data_ref().map_or(0, Bytes::len);
        }
    };
    let _ = tokio::time::timeout(discard_timeout(), all).await;
}

/// A kind of request, with a limit of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Originate,
    OriginateBatch,
    Withdraw,
    WithdrawBatch,
    /// Of its own, so that ordinary batches cannot take an urgent one's place.
    OriginateUrgent,
    WithdrawUrgent,
    /// Every other change, such as `CompleteReplay`.
    OtherWrite,
    Read,
    /// `WatchPeers`, and reflection, which is a stream too.
    Watch,
    /// On its own because each one holds the prefixes its client has, so its
    /// memory grows with the table (ADR-083).
    WatchRoutes,
}

impl Lane {
    pub(crate) const ALL: [Self; 10] = [
        Self::Originate,
        Self::OriginateBatch,
        Self::Withdraw,
        Self::WithdrawBatch,
        Self::OriginateUrgent,
        Self::WithdrawUrgent,
        Self::OtherWrite,
        Self::Read,
        Self::Watch,
        Self::WatchRoutes,
    ];

    /// The lane of the RPC at `path`. One that is not classified is a change,
    /// as it is for [`required_access`].
    pub(crate) fn of(path: &str) -> Self {
        match path {
            "/ironbgp.v1.OriginationService/OriginateRoute" => Self::Originate,
            "/ironbgp.v1.OriginationService/OriginateRoutes" => Self::OriginateBatch,
            "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute" => Self::Withdraw,
            "/ironbgp.v1.OriginationService/WithdrawOriginatedRoutes" => Self::WithdrawBatch,
            "/ironbgp.v1.OriginationService/OriginateUrgentRoutes" => Self::OriginateUrgent,
            "/ironbgp.v1.OriginationService/WithdrawUrgentRoutes" => Self::WithdrawUrgent,
            "/ironbgp.v1.RibService/WatchRoutes" => Self::WatchRoutes,
            "/ironbgp.v1.PeerService/WatchPeers" | REFLECTION => Self::Watch,
            other => match required_access(other) {
                RpcAccess::Read => Self::Read,
                RpcAccess::Write => Self::OtherWrite,
            },
        }
    }

    /// How many requests of the lane are worked on at once. Batches are
    /// applied one hold of the state lock at a time whatever their number, so
    /// a few that are parsed meanwhile keep it busy; more cost only memory.
    pub(crate) const fn places(self) -> usize {
        match self {
            Self::OriginateBatch | Self::WithdrawBatch => 4,
            Self::Originate | Self::Withdraw => 64,
            Self::OtherWrite | Self::Watch => 16,
            Self::Read => 48,
            Self::OriginateUrgent | Self::WithdrawUrgent | Self::WatchRoutes => 8,
        }
    }

    /// The `kind` label of the metric, and what the refusal calls it.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Originate => "originate",
            Self::OriginateBatch => "originate_batch",
            Self::Withdraw => "withdraw",
            Self::WithdrawBatch => "withdraw_batch",
            Self::OriginateUrgent => "originate_urgent",
            Self::WithdrawUrgent => "withdraw_urgent",
            Self::OtherWrite => "other_write",
            Self::Read => "read",
            Self::Watch => "watch",
            Self::WatchRoutes => "watch_routes",
        }
    }

    /// Whether the place is held until the response has been sent ("How long a
    /// place is held", above).
    fn holds_response(self) -> bool {
        !self.is_withdrawal()
    }

    /// Whether its requests are withdrawals, which no other lane may keep out
    /// ("A withdrawal is never refused for an origination", above).
    const fn is_withdrawal(self) -> bool {
        matches!(
            self,
            Self::Withdraw | Self::WithdrawBatch | Self::WithdrawUrgent
        )
    }
}

/// The places of every lane but the withdrawals'.
pub(crate) const OTHER_PLACES: usize = {
    let mut others = 0;
    let mut i = 0;
    while i < Lane::ALL.len() {
        if !Lane::ALL[i].is_withdrawal() {
            others += Lane::ALL[i].places();
        }
        i += 1;
    }
    others
};

// "A withdrawal is never refused for an origination", above.
const _: () = assert!(OTHER_PLACES + WITHDRAWAL_STREAMS <= MAX_STREAMS as usize);

/// A request's place in its lane, given back when the last clone is dropped.
/// In the request's extensions, for work that outlives the request.
#[derive(Clone)]
pub(crate) struct InProgress(
    #[expect(dead_code, reason = "held for its drop")] Arc<OwnedSemaphorePermit>,
);

/// The lanes' places, as a server layer.
#[derive(Clone)]
pub(crate) struct RequestLimits(Arc<Lanes>);

struct Lanes {
    places: [Arc<Semaphore>; Lane::ALL.len()],
    refused: [LogLimit; Lane::ALL.len()],
}

impl RequestLimits {
    pub(crate) fn new() -> Self {
        for lane in Lane::ALL {
            metrics::counter!(
                "ironbgpd_management_requests_refused_total",
                "kind" => lane.label()
            )
            .increment(0);
        }
        Self(Arc::new(Lanes {
            places: Lane::ALL.map(|lane| Arc::new(Semaphore::new(lane.places()))),
            refused: Default::default(),
        }))
    }

    fn enter(&self, lane: Lane) -> Option<InProgress> {
        #[cfg(test)]
        let lane = match lane {
            _ if !crate::daemon::mutants::active(
                crate::daemon::mutants::Mutant::WithdrawalsShareLanes,
            ) =>
            {
                lane
            }
            Lane::Withdraw => Lane::Originate,
            Lane::WithdrawBatch => Lane::OriginateBatch,
            Lane::WithdrawUrgent => Lane::OriginateUrgent,
            lane => lane,
        };
        let place = Arc::clone(&self.0.places[lane as usize])
            .try_acquire_owned()
            .ok()?;
        Some(InProgress(Arc::new(place)))
    }

    /// Counts and logs a refusal, and words the answer.
    fn refuse(&self, lane: Lane, method: &str) -> Status {
        let (kind, limit) = (lane.label(), lane.places());
        metrics::counter!("ironbgpd_management_requests_refused_total", "kind" => kind)
            .increment(1);
        if let Some(refused) = self.0.refused[lane as usize].event() {
            tracing::warn!(
                kind,
                limit,
                refused,
                "management requests refused: too many in progress"
            );
        }
        Status::aborted(format!(
            "{method}: {limit} requests of this kind ({kind}) are in progress, the most the \
             daemon works on at once; nothing of this one was applied, so send it again after a \
             pause"
        ))
    }

    /// Free places in `lane`.
    #[cfg(test)]
    pub(crate) fn free(&self, lane: Lane) -> usize {
        self.0.places[lane as usize].available_permits()
    }
}

impl<S> Layer<S> for RequestLimits {
    type Service = Limited<S>;

    fn layer(&self, inner: S) -> Limited<S> {
        Limited {
            inner,
            limits: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Limited<S> {
    inner: S,
    limits: RequestLimits,
}

impl<S> Service<http::Request<Body>> for Limited<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        let path = request.uri().path();
        let lane = Lane::of(path);
        let reflection = path == REFLECTION;
        let Some(place) = self.limits.enter(lane) else {
            let status = self.limits.refuse(lane, path);
            return Box::pin(async move {
                discard(request.into_body()).await;
                Ok(status.into_http())
            });
        };
        request.extensions_mut().insert(place.clone());
        // A client of the reflection stream sends for as long as it likes.
        let request = if reflection {
            request
        } else {
            request.map(|body| {
                Body::new(Arriving {
                    body,
                    deadline: None,
                })
            })
        };
        let response = self.inner.call(request);
        Box::pin(async move {
            let response = response.await?;
            Ok(if lane.holds_response() {
                response.map(|body| {
                    Body::new(Held {
                        body,
                        place: Some(place),
                    })
                })
            } else {
                response
            })
        })
    }
}

/// A request's message, which must arrive within [`ARRIVAL_TIMEOUT`] of the
/// first time the server had to wait for it.
struct Arriving {
    body: Body,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl http_body::Body for Arriving {
    type Data = <Body as http_body::Body>::Data;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Status>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.body).poll_frame(cx) {
            return Poll::Ready(frame);
        }
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(ARRIVAL_TIMEOUT)));
        deadline.as_mut().poll(cx).map(|()| {
            Some(Err(Status::aborted(format!(
                "the request's message did not arrive within {} s; nothing of it was applied",
                ARRIVAL_TIMEOUT.as_secs()
            ))))
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A response that holds its request's place until it has been sent or dropped.
///
/// The server takes a whole message from the body as soon as the client's
/// window has room for one octet, and the trailers after it, so the end of the
/// body does not mean that anything was sent. The data it was given does: it
/// is dropped once it has been written.
struct Held {
    body: Body,
    /// `None` once the body has ended. Given back before the server sees that
    /// end, so before the client does, and the client's next request finds it.
    place: Option<InProgress>,
}

/// Data of a response, and the place it holds.
struct HeldData {
    data: Bytes,
    _place: InProgress,
}

impl AsRef<[u8]> for HeldData {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl http_body::Body for Held {
    type Data = <Body as http_body::Body>::Data;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Status>>> {
        let frame = match ready!(Pin::new(&mut self.body).poll_frame(cx)) {
            Some(Ok(frame)) => frame,
            end => {
                self.place = None;
                return Poll::Ready(end);
            }
        };
        let place = if frame.is_trailers() || self.body.is_end_stream() {
            self.place.take()
        } else {
            self.place.clone()
        };
        let frame = match place {
            Some(place) => frame.map_data(|data| {
                Bytes::from_owner(HeldData {
                    data,
                    _place: place,
                })
            }),
            None => frame,
        };
        Poll::Ready(Some(Ok(frame)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
