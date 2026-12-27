//! One station's connection: dial, say who we are, dump, then follow.

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use ironbgp_bmp::{encode, message::TerminationReason};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};

use super::{Next, Stations};
use crate::config::BmpStationConfig;

/// How the connection to a station is timed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    /// How long a dial may take.
    pub(super) connect: Duration,
    /// The wait before the first retry, doubled for each that follows.
    pub(super) first_retry: Duration,
    /// The longest wait. A connection that lasted this long starts over with
    /// the first.
    pub(super) longest_retry: Duration,
    /// How long a station may take no octet of what is being written.
    pub(super) stall: Duration,
}

impl Timing {
    /// RFC 7854 §3.2: "Retries MUST be subject to some variety of backoff.
    /// Exponential backoff with a default initial backoff of 30 seconds and a
    /// maximum of 720 seconds is suggested." The other two are ours.
    const DEFAULT: Self = Self {
        connect: Duration::from_secs(10),
        first_retry: Duration::from_secs(30),
        longest_retry: Duration::from_secs(720),
        stall: Duration::from_secs(300),
    };
}

/// Probes an idle connection, so that a station that went away without closing
/// it is noticed though nothing is being sent: after 60 s, then every 10 s.
fn keepalive() -> socket2::TcpKeepalive {
    socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
}

/// Why a connection to a station ended, or never came to be.
#[derive(Debug)]
pub(super) enum Ended {
    ConnectFailed(std::io::Error),
    /// The station ended its side. RFC 7854 §3.2: "If the monitoring station
    /// intends to end or restart BMP processing, it simply drops the
    /// connection."
    ClosedByStation,
    Failed(std::io::Error),
    /// It took nothing for [`Timing::stall`].
    Stalled,
    /// Its queue passed the bound ([`super::LIFECYCLE_BOUND`]).
    Behind,
    /// The daemon is stopping, and the station has been told.
    Stopped,
}

impl Ended {
    pub(super) const LABELS: [&'static str; 5] = [
        "connect_failed",
        "closed_by_station",
        "failed",
        "stalled",
        "behind",
    ];

    /// The `reason` label of its counter.
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::ConnectFailed(_) => "connect_failed",
            Self::ClosedByStation => "closed_by_station",
            Self::Failed(_) => "failed",
            Self::Stalled => "stalled",
            Self::Behind => "behind",
            Self::Stopped => "stopped",
        }
    }
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectFailed(e) => write!(f, "could not connect: {e}"),
            Self::ClosedByStation => f.write_str("the station closed the connection"),
            Self::Failed(e) => write!(f, "the connection failed: {e}"),
            Self::Stalled => f.write_str("the station stopped reading"),
            Self::Behind => f.write_str(
                "the station read too slowly for the sessions that came and went; it is sent \
                 the whole state again when it reconnects",
            ),
            Self::Stopped => f.write_str("ironbgpd is stopping"),
        }
    }
}

/// The waits between connections.
#[derive(Debug)]
pub(super) struct Backoff {
    timing: Timing,
    next: Duration,
}

impl Backoff {
    pub(super) fn new(timing: Timing) -> Self {
        Self {
            timing,
            next: timing.first_retry,
        }
    }

    /// The wait after a connection that lasted `up` (zero if there was none).
    pub(super) fn after(&mut self, up: Duration) -> Duration {
        if up >= self.timing.longest_retry {
            self.next = self.timing.first_retry;
        }
        let wait = self.next;
        self.next = (wait * 2).min(self.timing.longest_retry);
        wait
    }
}

/// Keeps station `index` connected until the daemon stops. It runs for the
/// life of the daemon, whatever becomes of the station.
pub(crate) fn run(
    config: &BmpStationConfig,
    index: usize,
    stations: &Arc<Stations>,
) -> impl Future<Output = ()> + Send + 'static {
    run_with(config, index, stations, Timing::DEFAULT)
}

pub(super) fn run_with(
    config: &BmpStationConfig,
    index: usize,
    stations: &Arc<Stations>,
    timing: Timing,
) -> impl Future<Output = ()> + Send + 'static {
    let station = Station::new(config, index, stations, timing);
    // Here and not in the task, so that a stop can't miss one just spawned.
    let running = stations.enter();
    async move {
        let _running = running;
        station.keep_connected().await;
    }
}

/// sysDescr: "the full name and version identification of the system's hardware
/// type, software operating-system, and networking software" (RFC 1213), here
/// of the software that speaks BGP.
fn system_description() -> String {
    format!(
        "ironbgpd {} ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

pub(super) struct Station {
    address: SocketAddr,
    initiation: Bytes,
    index: usize,
    stations: Arc<Stations>,
    timing: Timing,
}

impl Station {
    pub(super) fn new(
        config: &BmpStationConfig,
        index: usize,
        stations: &Arc<Stations>,
        timing: Timing,
    ) -> Self {
        Self {
            address: SocketAddr::new(config.address, config.port),
            initiation: encode::initiation(&system_description(), &config.reported_name()),
            index,
            stations: Arc::clone(stations),
            timing,
        }
    }

    async fn keep_connected(&self) {
        let label = self.address.to_string();
        crate::metrics::init_bmp_station(&label, &Ended::LABELS);
        let mut backoff = Backoff::new(self.timing);
        loop {
            let (ended, up) = tokio::select! {
                connected = self.connect() => match connected {
                    Ok(stream) => {
                        tracing::info!(station = %self.address, "connected to the BMP station");
                        crate::metrics::set_bmp_station_connected(&label, true);
                        let since = Instant::now();
                        let ended = self.serve(stream).await;
                        self.stations.unsubscribe(self.index);
                        crate::metrics::set_bmp_station_connected(&label, false);
                        (ended, since.elapsed())
                    }
                    Err(e) => (Ended::ConnectFailed(e), Duration::ZERO),
                },
                () = self.stations.stop_requested() => return,
            };
            if matches!(ended, Ended::Stopped) {
                return;
            }
            crate::metrics::on_bmp_station_ended(&label, ended.label());
            let wait = backoff.after(up);
            tracing::warn!(
                station = %self.address,
                reason = ended.label(),
                retry_in_secs = wait.as_secs(),
                "no BMP to this station: {ended}"
            );
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.stations.stop_requested() => return,
            }
        }
    }

    async fn connect(&self) -> std::io::Result<TcpStream> {
        let stream = tokio::time::timeout(self.timing.connect, TcpStream::connect(self.address))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
        // Neither is needed for the stream to be right, so a failure costs
        // latency or a late notice and nothing else.
        let _ = stream.set_nodelay(true);
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive());
        Ok(stream)
    }

    /// Runs one connection to its end.
    pub(super) async fn serve(&self, stream: impl AsyncRead + AsyncWrite + Send) -> Ended {
        let (reader, writer) = tokio::io::split(stream);
        tokio::select! {
            // First what ends the connection without the writer noticing: it
            // may be waiting for a station that reads nothing.
            biased;
            () = self.fell_behind() => Ended::Behind,
            ended = until_closed(reader) => ended,
            ended = self.send(writer) => ended,
        }
    }

    /// Resolves once the station's queue has passed its bound.
    async fn fell_behind(&self) {
        while !self.stations.is_behind(self.index) {
            self.stations.overflowed(self.index).await;
        }
    }

    /// Writes the stream of RFC 7854 §3.3: "It MUST begin by sending an
    /// Initiation message. It subsequently sends a Peer Up message over the
    /// BMP session for each of its monitored BGP peers that is in the
    /// Established state", and then what happens.
    async fn send(&self, mut writer: impl AsyncWrite + Unpin) -> Ended {
        let mut dump =
            std::iter::once(self.initiation.clone()).chain(self.stations.subscribe(self.index));
        loop {
            // Only ever between two messages, so the Termination is readable.
            if self.stations.is_stopping() {
                return self.say_goodbye(writer).await;
            }
            let message = match dump
                .next()
                .map_or_else(|| self.stations.next(self.index), Next::Send)
            {
                Next::Send(message) => message,
                Next::Behind => return Ended::Behind,
                Next::Wait => {
                    tokio::select! {
                        () = self.stations.woken(self.index) => {}
                        () = self.stations.stop_requested() => {}
                    }
                    continue;
                }
            };
            if let Err(ended) = self.write(&mut writer, message).await {
                return ended;
            }
        }
    }

    /// RFC 7854 §4.5: "Once the router has sent a termination message, it MUST
    /// close the TCP session without sending any further messages."
    async fn say_goodbye(&self, mut writer: impl AsyncWrite + Unpin) -> Ended {
        let farewell = encode::termination(
            TerminationReason::AdministrativelyClosed,
            Some("ironbgpd is stopping"),
        );
        if let Err(ended) = self.write(&mut writer, farewell).await {
            return ended;
        }
        let _ = writer.shutdown().await;
        Ended::Stopped
    }

    async fn write(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        mut message: Bytes,
    ) -> Result<(), Ended> {
        while !message.is_empty() {
            match tokio::time::timeout(self.timing.stall, writer.write_buf(&mut message)).await {
                Err(_) => return Err(Ended::Stalled),
                Ok(Ok(0)) => {
                    return Err(Ended::Failed(std::io::ErrorKind::WriteZero.into()));
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return Err(Ended::Failed(e)),
            }
        }
        Ok(())
    }
}

/// Reads and discards until the station closes the connection. It has nothing
/// to say (RFC 7854 §3.2: "No BMP message is ever sent from the monitoring
/// station to the monitored router"), and the router "MAY silently discard any
/// data sent by the monitoring station".
async fn until_closed(mut reader: impl AsyncRead + Unpin) -> Ended {
    let mut discarded = [0_u8; 1024];
    loop {
        match reader.read(&mut discarded).await {
            Ok(0) => return Ended::ClosedByStation,
            Ok(_) => {}
            Err(e) => return Ended::Failed(e),
        }
    }
}
