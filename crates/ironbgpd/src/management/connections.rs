//! Which connections the management server takes, and for how long (ADR-096,
//! #624).
//!
//! Every connection costs a file descriptor, and BGP, the route store and the
//! log need descriptors too. So the number of management connections is
//! bounded, in two pools that cannot take each other's places:
//!
//! - **Starting**: accepted, and not yet shown to be a client. A connection
//!   leaves this pool when its TLS handshake (with mutual TLS) has finished
//!   and the 24 octets every HTTP/2 client sends first (RFC 9113 §3.4) have
//!   arrived. It has [`START_TIMEOUT`] for both. There are [`MAX_STARTING`]
//!   places; when they are taken, a new connection takes the place of the
//!   **oldest**. So connections that send nothing, or that have no
//!   certificate, cannot keep a client out by sitting there: a client needs
//!   only to finish before [`MAX_STARTING`] more connections arrive.
//! - **Open**: handed to the server. There are `max_connections` places; when
//!   they are taken, a new connection is closed, and the ones that are open
//!   stay.
//!
//! A place is a value: the starting task, or the permit inside
//! [`Connection`]. Whatever ends the one (an error, a timeout, a panic, the
//! server dropping the socket) drops the other and closes the descriptor with
//! it, so there is no path on which a place has to be given back by hand.
//!
//! An open connection may be idle for as long as it likes: a controller that
//! has nothing to change is idle. One whose host has vanished is found by TCP
//! keepalive ([`keepalive`]), which the other host's kernel answers, so it
//! never ends the connection of a client that is busy, stopped in a debugger
//! or slow to read. An HTTP/2 ping would: the client's own code has to answer
//! it.

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures::Stream;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::{AbortHandle, Id, JoinError, JoinSet},
};
use tokio_rustls::TlsAcceptor;
use tonic::transport::server::Connected;

use super::{access::ClientIdentity, gate::certificate_identities};
#[cfg(test)]
use crate::daemon::mutants::{Mutant, active as mutant};
use crate::supervision::log_limit::LogLimit;

/// Connections that may be starting at once. Any number works; a larger one
/// gives a client longer to finish its handshake during a flood, and costs
/// that many descriptors.
pub(crate) const MAX_STARTING: usize = 32;

/// How long a connection may take to start.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Pause after a failed `accept`. At the process's descriptor limit it fails
/// at once, every time, until a descriptor is closed.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// What every HTTP/2 client sends first (RFC 9113 §3.4: "The client sends the
/// client connection preface as the first application data octets of a
/// connection").
const PREFACE: [u8; 24] = *b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// The keepalive of a management connection: the kernel sends a probe after a
/// minute without traffic and ends the connection when six, ten seconds
/// apart, go unanswered. Two minutes in all.
///
/// While data is waiting to be acknowledged the kernel sends no probes and
/// its retransmission limit applies instead (Linux `tcp_retries2`: about 15
/// minutes). `TCP_USER_TIMEOUT` would shorten that, but it also ends a
/// connection whose client is alive and has not read for that long.
fn keepalive() -> socket2::TcpKeepalive {
    socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(6)
}

/// Why a connection was closed before it was served: the `reason` of
/// `ironbgpd_management_connections_refused_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// `max_connections` are open.
    Full,
    /// Displaced, while starting, by a newer connection.
    Displaced,
    /// It did not start within [`START_TIMEOUT`].
    Timeout,
    /// The TLS handshake failed, or what it sent is not HTTP/2.
    Failed,
}

impl Refusal {
    const ALL: [Self; 4] = [Self::Full, Self::Displaced, Self::Timeout, Self::Failed];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Full => "max_connections",
            Self::Displaced => "displaced",
            Self::Timeout => "start_timeout",
            Self::Failed => "start_failed",
        }
    }
}

/// Anything a connection can run over.
trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}

/// A connection that has started: the transport, and who is at the other end.
struct Started {
    io: Box<dyn Transport>,
    client: Client,
}

/// Who is at the other end of a connection, for the request gate.
#[derive(Clone, Debug, Default)]
pub(crate) struct Client {
    /// The names in the certificate TLS verified; `None` without TLS.
    pub(crate) identities: Option<Arc<[ClientIdentity]>>,
}

/// A connection being served. It holds its place until it is dropped.
pub(crate) struct Connection {
    io: Box<dyn Transport>,
    /// How much of [`PREFACE`], read while starting, the server has been given.
    replayed: usize,
    client: Client,
    _place: OwnedSemaphorePermit,
    _open: OpenGauge,
}

impl Connected for Connection {
    type ConnectInfo = Client;

    fn connect_info(&self) -> Client {
        self.client.clone()
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let left = &PREFACE[self.replayed..];
        if left.is_empty() {
            return Pin::new(&mut self.io).poll_read(cx, buf);
        }
        let n = left.len().min(buf.remaining());
        buf.put_slice(&left[..n]);
        self.replayed += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// `ironbgpd_management_connections`, counted up while this lives.
struct OpenGauge;

impl OpenGauge {
    fn new() -> Self {
        metrics::gauge!("ironbgpd_management_connections").increment(1.0);
        Self
    }
}

impl Drop for OpenGauge {
    fn drop(&mut self) {
        metrics::gauge!("ironbgpd_management_connections").decrement(1.0);
    }
}

/// Waits for `stream` to show that it is a client: the TLS handshake if there
/// is one, then the HTTP/2 preface.
async fn start(stream: TcpStream, tls: Option<TlsAcceptor>) -> Result<Started, Refusal> {
    let starting = async {
        let (mut io, client): (Box<dyn Transport>, _) = match tls {
            None => (Box::new(stream), Client::default()),
            Some(tls) => {
                let stream = tls.accept(stream).await?;
                // The first certificate is the client's own; TLS has verified
                // that it chains to `client_ca`.
                let identities = stream
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(<[_]>::first)
                    .map(|own| certificate_identities(own).into());
                (Box::new(stream), Client { identities })
            }
        };
        let mut sent = [0; PREFACE.len()];
        io.read_exact(&mut sent).await?;
        if sent != PREFACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not an HTTP/2 client",
            ));
        }
        Ok(Started { io, client })
    };
    match tokio::time::timeout(START_TIMEOUT, starting).await {
        Ok(Ok(started)) => Ok(started),
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "management connection did not start");
            Err(Refusal::Failed)
        }
        Err(_) => Err(Refusal::Timeout),
    }
}

fn max_starting() -> usize {
    #[cfg(test)]
    if mutant(Mutant::ConnectionsUnlimited) {
        return usize::MAX;
    }
    MAX_STARTING
}

/// The management listener, as the stream of connections to serve.
pub(crate) struct Connections {
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    max: usize,
    places: Arc<Semaphore>,
    starting: JoinSet<Result<Started, Refusal>>,
    /// The tasks of `starting`, oldest first.
    oldest: VecDeque<AbortHandle>,
    refused: [LogLimit; Refusal::ALL.len()],
    accept_errors: LogLimit,
}

impl Connections {
    pub(crate) fn new(listener: TcpListener, tls: Option<TlsAcceptor>, max: usize) -> Self {
        for reason in Refusal::ALL {
            metrics::counter!(
                "ironbgpd_management_connections_refused_total",
                "reason" => reason.label()
            )
            .increment(0);
        }
        Self {
            listener,
            tls,
            max,
            places: Arc::new(Semaphore::new(max)),
            starting: JoinSet::new(),
            oldest: VecDeque::new(),
            refused: Default::default(),
            accept_errors: LogLimit::default(),
        }
    }

    /// The connections, for `serve_with_incoming`. Never ends. Dropping it
    /// closes the listener and every connection that is starting.
    pub(crate) fn stream(self) -> impl Stream<Item = io::Result<Connection>> {
        futures::stream::unfold(self, |mut connections| async {
            let next = connections.next().await;
            Some((Ok(next), connections))
        })
    }

    /// Test only: a start that panics.
    #[cfg(test)]
    pub(crate) fn panic_while_starting(&mut self) {
        let task = self
            .starting
            .spawn(async { panic!("injected: a connection that is starting") });
        self.oldest.push_back(task);
    }

    async fn next(&mut self) -> Connection {
        loop {
            tokio::select! {
                biased;
                Some(ended) = self.starting.join_next_with_id() => {
                    if let Some(connection) = self.ended(ended) {
                        return connection;
                    }
                }
                // Not while one is being displaced: so there are never more
                // than `MAX_STARTING + 1`.
                accepted = self.listener.accept(), if self.starting.len() <= max_starting() => {
                    match accepted {
                        Ok((stream, _)) => self.begin(stream),
                        Err(e) => self.accept_failed(&e).await,
                    }
                }
            }
        }
    }

    fn begin(&mut self, stream: TcpStream) {
        // Neither can fail on a connected socket in a way that matters here.
        let _ = stream.set_nodelay(true);
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive());
        let task = self.starting.spawn(start(stream, self.tls.clone()));
        self.oldest.push_back(task);
        #[cfg(test)]
        if mutant(Mutant::NewestDisplaced) {
            self.oldest.rotate_right(1);
        }
        if self.starting.len() > max_starting()
            && let Some(oldest) = self.oldest.front()
        {
            // If it has just finished this does nothing, and its place is
            // free anyway.
            oldest.abort();
        }
    }

    /// A connection stopped starting: serve it if it started and there is a
    /// place, or close it.
    fn ended(
        &mut self,
        ended: Result<(Id, Result<Started, Refusal>), JoinError>,
    ) -> Option<Connection> {
        let (id, started) = match ended {
            Ok(ended) => ended,
            Err(e) if e.is_cancelled() => (e.id(), Err(Refusal::Displaced)),
            Err(e) => {
                tracing::error!(error = %e, "starting a management connection panicked");
                (e.id(), Err(Refusal::Failed))
            }
        };
        self.oldest.retain(|task| task.id() != id);
        #[cfg(test)]
        if mutant(Mutant::PlaceLeakedOnFailedStart) && started.is_err() {
            self.places.forget_permits(1);
        }
        #[cfg(test)]
        if mutant(Mutant::ConnectionsUnlimited) {
            self.places.add_permits(1);
        }
        let started = started.and_then(|started| {
            let place = Arc::clone(&self.places)
                .try_acquire_owned()
                .map_err(|_| Refusal::Full)?;
            Ok((started, place))
        });
        match started {
            Ok((Started { io, client }, place)) => Some(Connection {
                io,
                replayed: 0,
                client,
                _place: place,
                _open: OpenGauge::new(),
            }),
            Err(reason) => {
                self.refuse(reason);
                None
            }
        }
    }

    fn refuse(&self, reason: Refusal) {
        metrics::counter!(
            "ironbgpd_management_connections_refused_total",
            "reason" => reason.label()
        )
        .increment(1);
        if let Some(refused) = self.refused[reason as usize].event() {
            tracing::warn!(
                reason = reason.label(),
                refused,
                max_connections = self.max,
                max_starting = MAX_STARTING,
                "management connections closed before they were served"
            );
        }
    }

    async fn accept_failed(&self, error: &io::Error) {
        metrics::counter!("ironbgpd_management_accept_errors_total").increment(1);
        if let Some(errors) = self.accept_errors.event() {
            tracing::warn!(%error, errors, "management listener accept error");
        }
        tokio::time::sleep(ACCEPT_RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::FutureExt as _;
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    /// A transport that writes down what is asked of it.
    struct Recorder {
        calls: Arc<Mutex<Vec<String>>>,
        vectored: bool,
    }

    impl Recorder {
        fn record(&self, call: &str, data: &[u8]) {
            let data = String::from_utf8_lossy(data);
            self.calls.lock().unwrap().push(format!("{call} {data}"));
        }
    }

    impl AsyncRead for Recorder {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for Recorder {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.record("write", buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let all: Vec<u8> = bufs.iter().flat_map(|buf| buf.iter().copied()).collect();
            self.record("vectored", &all);
            Poll::Ready(Ok(all.len()))
        }

        fn is_write_vectored(&self) -> bool {
            self.vectored
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.record("flush", b"");
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.record("shutdown", b"");
            Poll::Ready(Ok(()))
        }
    }

    /// The transport under a connection gets every call as it was made. Over
    /// TLS a flush that is lost leaves data unsent, and a shutdown that is
    /// lost leaves out `close_notify`.
    #[test]
    fn writes_go_to_the_transport_as_they_are() {
        for vectored in [true, false] {
            let calls = Arc::default();
            let mut connection = Connection {
                io: Box::new(Recorder {
                    calls: Arc::clone(&calls),
                    vectored,
                }),
                replayed: 0,
                client: Client::default(),
                _place: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
                _open: OpenGauge::new(),
            };
            assert_eq!(connection.is_write_vectored(), vectored);
            async {
                assert_eq!(connection.write(b"one").await.unwrap(), 3);
                let parts = [io::IoSlice::new(b"tw"), io::IoSlice::new(b"o")];
                assert_eq!(connection.write_vectored(&parts).await.unwrap(), 3);
                connection.flush().await.unwrap();
                connection.shutdown().await.unwrap();
            }
            .now_or_never()
            .expect("the transport is always ready");
            assert_eq!(
                *calls.lock().unwrap(),
                ["write one", "vectored two", "flush ", "shutdown "]
            );
        }
    }
}
