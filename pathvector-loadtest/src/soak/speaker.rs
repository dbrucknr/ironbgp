//! Simulated BGP peers that keep the table the daemon sends them.
//!
//! [`Peer`] outlives its sessions: its [`ObservedTable`] is filled by the
//! reader of whichever session is up and emptied when that session is lost.
//! The reader can be paused, which is how the slow outbound peer is made; the
//! writer keeps sending KEEPALIVEs meanwhile, so the daemon sees a live peer
//! that has stopped reading rather than a dead one.

use std::{
    fmt, io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpSocket,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{sleep_until, timeout},
};

use super::{
    table::ObservedTable,
    wire::{self, HEADER_LEN, Message},
};

/// Who a simulated peer is.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub name: &'static str,
    /// Source address; the daemon identifies the peer by it.
    pub addr: Ipv4Addr,
    pub asn: u32,
    pub hold: u16,
    /// A small `SO_RCVBUF`, so that not reading backs up quickly.
    pub recv_buffer: Option<u32>,
}

/// Why a session could not be brought up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    Io(String),
    /// The connection was accepted and no OPEN arrived in time.
    Silent,
    /// The connection closed before the session was up.
    Closed,
    Notification {
        code: u8,
        subcode: u8,
    },
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Silent => write!(f, "connection accepted but no OPEN in time"),
            Self::Closed => write!(f, "connection closed during the handshake"),
            Self::Notification { code, subcode } => {
                write!(f, "NOTIFICATION {code}/{subcode} during the handshake")
            }
        }
    }
}

/// What has been seen on the current (or last) session.
#[derive(Debug, Clone, Default)]
pub struct Link {
    /// Whether a session was established and has not ended.
    pub up: bool,
    /// How it ended, if it did.
    pub ended: Option<String>,
    /// `(code, subcode)` of a NOTIFICATION from the daemon.
    pub notification: Option<(u8, u8)>,
    /// When the harness read that NOTIFICATION.
    pub notification_at: Option<Instant>,
    /// When a read of the socket returned end-of-file or failed: the TCP
    /// connection itself ending, which `up` does not show, since a
    /// NOTIFICATION also clears that. Never set by the harness's own close.
    pub transport_closed: Option<Instant>,
    last_rx: Option<Instant>,
    /// Longest silence between messages from the daemon.
    max_gap: Duration,
    /// The longest not yet judged, carried across sessions.
    unjudged: Duration,
    paused: bool,
    pub updates_rx: u64,
    pub bytes_rx: u64,
}

impl Link {
    /// The silence still running, if it counts.
    fn running(&self) -> Duration {
        match self.last_rx {
            Some(t) if self.up && !self.paused => t.elapsed(),
            _ => Duration::ZERO,
        }
    }

    fn count(&mut self, gap: Duration) {
        self.max_gap = self.max_gap.max(gap);
        self.unjudged = self.unjudged.max(gap);
    }

    /// Counts the running silence now, before something stops it being seen.
    fn fold_silence(&mut self) {
        let running = self.running();
        self.count(running);
    }

    fn heard(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last_rx.replace(now)
            && !self.paused
        {
            self.count(now - last);
        }
    }
}

#[derive(Default)]
struct Shared {
    table: Mutex<ObservedTable>,
    link: Mutex<Link>,
    /// Messages the harness could not decode, over all sessions.
    decode_errors: Mutex<Vec<String>>,
}

struct SendJob {
    msgs: Vec<Vec<u8>>,
    done: oneshot::Sender<io::Result<()>>,
}

struct Session {
    tx: mpsc::Sender<SendJob>,
    pause: watch::Sender<bool>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Session {
    async fn stop(self) {
        self.writer.abort();
        self.reader.abort();
        let _ = self.writer.await;
        let _ = self.reader.await;
    }
}

/// A simulated peer.
pub struct Peer {
    pub spec: Spec,
    shared: Arc<Shared>,
    session: Option<Session>,
}

impl Peer {
    #[must_use]
    pub fn new(spec: Spec) -> Self {
        Self {
            spec,
            shared: Arc::default(),
            session: None,
        }
    }

    /// The table built from this peer's sessions.
    ///
    /// # Panics
    ///
    /// If a reader task panicked while holding it.
    pub fn table<T>(&self, f: impl FnOnce(&mut ObservedTable) -> T) -> T {
        f(&mut self.shared.table.lock().unwrap())
    }

    #[must_use]
    pub fn link(&self) -> Link {
        self.shared.link.lock().unwrap().clone()
    }

    #[must_use]
    pub fn is_up(&self) -> bool {
        self.session.is_some() && self.shared.link.lock().unwrap().up
    }

    /// When a read of the current (or last) session's socket returned
    /// end-of-file or failed, if one has.
    #[must_use]
    pub fn transport_closed(&self) -> Option<Instant> {
        self.shared.link.lock().unwrap().transport_closed
    }

    /// When the TCP connection was seen to end, if that was by `deadline`.
    /// Waits for it until `deadline` and no longer: the deadline is fixed by
    /// the caller from the event it is measured from, not restarted here.
    pub async fn closed_by(&self, deadline: Instant) -> Option<Instant> {
        loop {
            if let Some(at) = self.transport_closed() {
                return (at <= deadline).then_some(at);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[must_use]
    pub fn decode_errors(&self) -> Vec<String> {
        self.shared.decode_errors.lock().unwrap().clone()
    }

    /// Connects and completes the handshake, offering `open_as` in the OPEN
    /// (normally the peer's own AS).
    ///
    /// # Errors
    ///
    /// See [`ConnectError`]. `limit` bounds the whole attempt.
    pub async fn connect_as(
        &mut self,
        dst: SocketAddr,
        open_as: u32,
        limit: Duration,
    ) -> Result<(), ConnectError> {
        self.close().await;
        let attempt = handshake(self.spec, dst, open_as, &self.shared.decode_errors);
        let (rd, wr) = timeout(limit, attempt)
            .await
            .unwrap_or(Err(ConnectError::Silent))?;
        {
            let mut link = self.shared.link.lock().unwrap();
            *link = Link {
                up: true,
                last_rx: Some(Instant::now()),
                unjudged: link.unjudged,
                ..Link::default()
            };
        }
        let (tx, rx) = mpsc::channel(4);
        let (pause, paused) = watch::channel(false);
        let interval = Duration::from_secs(u64::from((self.spec.hold / 3).max(1)));
        self.session = Some(Session {
            tx,
            pause,
            reader: tokio::spawn(reader_task(rd, Arc::clone(&self.shared), paused)),
            writer: tokio::spawn(writer_task(wr, rx, interval)),
        });
        Ok(())
    }

    /// Connects, retrying until `deadline` has passed. Returns how long it
    /// took, so a slow recovery shows up rather than being absorbed.
    ///
    /// # Errors
    ///
    /// The last failure, once `deadline` is spent.
    pub async fn connect_within(
        &mut self,
        dst: SocketAddr,
        deadline: Duration,
    ) -> Result<Duration, ConnectError> {
        let start = Instant::now();
        loop {
            let left = deadline.saturating_sub(start.elapsed());
            let attempt = left.min(Duration::from_secs(5));
            match self.connect_as(dst, self.spec.asn, attempt).await {
                Ok(()) => return Ok(start.elapsed()),
                Err(e) if start.elapsed() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Writes `msgs` in order.
    ///
    /// # Errors
    ///
    /// If there is no session, the write fails, or it takes longer than
    /// `limit` (the daemon has stopped reading).
    pub async fn send(&self, msgs: Vec<Vec<u8>>, limit: Duration) -> Result<(), String> {
        let name = self.spec.name;
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| format!("{name}: not connected"))?;
        let write = async {
            let (done, rx) = oneshot::channel();
            let ended = || format!("{name}: session writer ended");
            session
                .tx
                .send(SendJob { msgs, done })
                .await
                .map_err(|_| ended())?;
            rx.await
                .map_err(|_| ended())?
                .map_err(|e| format!("{name}: write failed: {e}"))
        };
        timeout(limit, write)
            .await
            .map_err(|_| format!("{name}: write not finished after {limit:?}"))?
    }

    /// The longest silence since the last call, over every session since,
    /// including one still running.
    ///
    /// # Panics
    ///
    /// If a session task panicked while holding the lock.
    #[must_use]
    pub fn take_silence(&self) -> Duration {
        let mut link = self.shared.link.lock().unwrap();
        let worst = link.unjudged.max(link.running());
        link.unjudged = Duration::ZERO;
        worst
    }

    /// Stops or resumes reading what the daemon sends.
    pub fn set_reading(&self, reading: bool) {
        if let Some(s) = &self.session {
            let mut link = self.shared.link.lock().unwrap();
            link.fold_silence();
            link.paused = !reading;
            // The pause is ours: it is not the daemon's silence.
            link.last_rx = Some(Instant::now());
            drop(link);
            let _ = s.pause.send(!reading);
        }
    }

    /// Drops the TCP connection without a NOTIFICATION, if there is one.
    pub async fn close(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        // Before the reader stops: what it has not heard by now is silence.
        self.shared.link.lock().unwrap().fold_silence();
        session.stop().await;
        self.shared.link.lock().unwrap().up = false;
        self.table(|t| t.clear(Instant::now()));
    }

    /// Sends Cease / Administrative Shutdown, then closes.
    ///
    /// # Errors
    ///
    /// If the NOTIFICATION cannot be written.
    pub async fn close_with_cease(&mut self) -> Result<(), String> {
        let sent = self
            .send(vec![wire::cease_shutdown()], Duration::from_secs(10))
            .await;
        self.close().await;
        sent
    }
}

async fn read_message(rd: &mut OwnedReadHalf) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; HEADER_LEN];
    rd.read_exact(&mut header).await?;
    let len = wire::body_len(&header).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body).await?;
    Ok((header[18], body))
}

async fn handshake(
    spec: Spec,
    dst: SocketAddr,
    open_as: u32,
    decode_errors: &Mutex<Vec<String>>,
) -> Result<(OwnedReadHalf, OwnedWriteHalf), ConnectError> {
    let io_err = |e: io::Error| ConnectError::Io(e.to_string());
    let sock = TcpSocket::new_v4().map_err(io_err)?;
    if let Some(size) = spec.recv_buffer {
        sock.set_recv_buffer_size(size).map_err(io_err)?;
    }
    sock.bind(SocketAddr::from((spec.addr, 0)))
        .map_err(io_err)?;
    let stream = sock.connect(dst).await.map_err(io_err)?;
    stream.set_nodelay(true).map_err(io_err)?;
    let (mut rd, mut wr) = stream.into_split();

    // A daemon refusing the peer may close before we have written.
    let write_err = |e: io::Error| match e.kind() {
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => ConnectError::Closed,
        _ => io_err(e),
    };
    wr.write_all(&wire::open(open_as, spec.hold, spec.addr))
        .await
        .map_err(write_err)?;
    // A later attempt may succeed, so a malformed message is kept here as
    // well as failing this one.
    let malformed = |why: String| {
        decode_errors.lock().unwrap().push(why.clone());
        ConnectError::Io(why)
    };
    let mut opened = false;
    loop {
        let (ty, body) = read_message(&mut rd).await.map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => ConnectError::Closed,
            io::ErrorKind::InvalidData => malformed(e.to_string()),
            _ => io_err(e),
        })?;
        match wire::decode(ty, &body).map_err(malformed)? {
            Message::Open { .. } if !opened => {
                opened = true;
                wr.write_all(&wire::keepalive()).await.map_err(write_err)?;
            }
            Message::Keepalive if opened => return Ok((rd, wr)),
            Message::Notification { code, subcode } => {
                return Err(ConnectError::Notification { code, subcode });
            }
            other => {
                return Err(malformed(format!(
                    "unexpected message during the handshake: {other:?}"
                )));
            }
        }
    }
}

async fn reader_task(
    mut rd: OwnedReadHalf,
    shared: Arc<Shared>,
    mut paused: watch::Receiver<bool>,
) {
    // Whether the read that ended the session saw the connection end.
    let (ended, closed) = loop {
        // A pause takes effect between messages.
        if paused.wait_for(|p| !*p).await.is_err() {
            return;
        }
        let (ty, body) = match read_message(&mut rd).await {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                shared.decode_errors.lock().unwrap().push(e.to_string());
                break (e.to_string(), false);
            }
            // End-of-file mid-message or a reset: the connection has ended.
            Err(e) => break (e.to_string(), true),
        };
        let at = Instant::now();
        let decoded = wire::decode(ty, &body);
        {
            let mut link = shared.link.lock().unwrap();
            // A malformed message is not a sign of life.
            if decoded.is_ok() {
                link.heard();
            }
            link.bytes_rx += (HEADER_LEN + body.len()) as u64;
        }
        match decoded {
            Ok(Message::Update(update)) => {
                shared.link.lock().unwrap().updates_rx += 1;
                shared.table.lock().unwrap().apply(&update, at);
            }
            Ok(Message::Notification { code, subcode }) => {
                let mut link = shared.link.lock().unwrap();
                link.notification = Some((code, subcode));
                link.notification_at = Some(at);
                drop(link);
                break (format!("NOTIFICATION {code}/{subcode}"), false);
            }
            Ok(Message::Keepalive) => {}
            Ok(other) => shared
                .decode_errors
                .lock()
                .unwrap()
                .push(format!("unexpected message in Established: {other:?}")),
            Err(e) => shared.decode_errors.lock().unwrap().push(e),
        }
    };
    // RFC 4271 §8.2.2: leaving Established deletes the routes of the session.
    shared.table.lock().unwrap().clear(Instant::now());
    {
        let mut link = shared.link.lock().unwrap();
        link.fold_silence();
        link.up = false;
        link.ended = Some(ended);
    }
    // RFC 9687 §5 (and RFC 4271 §6, for a NOTIFICATION): the connection is
    // closed after the NOTIFICATION. Whether it was is seen only here, where
    // a read returns end-of-file or fails; anything still sent is dropped.
    if !closed {
        let mut rest = vec![0u8; 64 * 1024];
        while let Ok(n) = rd.read(&mut rest).await
            && n > 0
        {}
    }
    shared.link.lock().unwrap().transport_closed = Some(Instant::now());
}

async fn writer_task(mut wr: OwnedWriteHalf, mut rx: mpsc::Receiver<SendJob>, interval: Duration) {
    let keepalive = wire::keepalive();
    let mut last_write = tokio::time::Instant::now();
    loop {
        tokio::select! {
            job = rx.recv() => {
                let Some(SendJob { msgs, done }) = job else { return };
                let mut result = Ok(());
                for m in &msgs {
                    if last_write.elapsed() >= interval {
                        result = wr.write_all(&keepalive).await;
                        last_write = tokio::time::Instant::now();
                    }
                    if result.is_ok() {
                        result = wr.write_all(m).await;
                        last_write = tokio::time::Instant::now();
                    }
                    if result.is_err() {
                        break;
                    }
                }
                let failed = result.is_err();
                let _ = done.send(result);
                if failed {
                    return;
                }
            }
            () = sleep_until(last_write + interval) => {
                if wr.write_all(&keepalive).await.is_err() {
                    return;
                }
                last_write = tokio::time::Instant::now();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// NOTIFICATION Send Hold Timer Expired (RFC 9687 §9: code 8; §6: subcode 0).
    fn send_hold_notification() -> Vec<u8> {
        let mut m = wire::keepalive();
        m[17] = 21;
        m[18] = wire::TYPE_NOTIFICATION;
        m.extend_from_slice(&[8, 0]);
        m
    }

    /// A peer with an Established session to a stand-in daemon, and the
    /// daemon's end of the connection.
    async fn established() -> (Peer, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst = listener.local_addr().unwrap();
        let mut peer = Peer::new(Spec {
            name: "test",
            addr: Ipv4Addr::LOCALHOST,
            asn: 65001,
            hold: 9,
            recv_buffer: None,
        });
        let daemon = async {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(&wire::open(65000, 9, Ipv4Addr::new(192, 0, 2, 1)))
                .await
                .unwrap();
            s.write_all(&wire::keepalive()).await.unwrap();
            s
        };
        let (connected, daemon) =
            tokio::join!(peer.connect_as(dst, 65001, Duration::from_secs(5)), daemon);
        connected.unwrap();
        assert!(peer.is_up());
        (peer, daemon)
    }

    async fn until(what: impl Fn() -> bool) -> bool {
        for _ in 0..500 {
            if what() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        what()
    }

    /// The case `up` cannot tell apart: a NOTIFICATION ends the session, but
    /// only end-of-file or a reset shows the connection closed (RFC 9687 §5).
    #[tokio::test]
    async fn a_notification_on_a_connection_left_open_is_not_a_close() {
        let (peer, mut daemon) = established().await;
        daemon.write_all(&send_hold_notification()).await.unwrap();
        assert!(until(|| !peer.is_up()).await, "the session ended");
        assert_eq!(peer.link().notification, Some((8, 0)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            peer.transport_closed().is_none(),
            "the socket is still open"
        );
        // What it still sends is read and dropped, without closing anything.
        daemon.write_all(&wire::keepalive()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(peer.transport_closed().is_none());
        // Once it closes, the peer sees it.
        drop(daemon);
        assert!(until(|| peer.transport_closed().is_some()).await);
    }

    #[tokio::test]
    async fn a_notification_then_a_close_is_seen_as_both() {
        let (peer, mut daemon) = established().await;
        daemon.write_all(&send_hold_notification()).await.unwrap();
        drop(daemon);
        assert!(until(|| peer.transport_closed().is_some()).await);
        assert!(!peer.is_up());
        assert_eq!(peer.link().notification, Some((8, 0)));
    }

    #[tokio::test]
    async fn a_close_without_a_notification_is_a_close() {
        let (peer, daemon) = established().await;
        drop(daemon);
        assert!(until(|| peer.transport_closed().is_some()).await);
        assert!(!peer.is_up());
        assert_eq!(peer.link().notification, None);
    }

    /// The deadline is the caller's, fixed from when the session ended: a
    /// close after it is not counted however long the session took to be
    /// seen ending. Scaled down: the window here is 300 ms.
    #[tokio::test]
    async fn a_close_is_counted_only_by_the_deadline_fixed_from_the_end() {
        const WINDOW: Duration = Duration::from_millis(300);
        // No NOTIFICATION; the daemon closes twice the window after the end.
        let (peer, daemon) = established().await;
        let ended = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(2 * WINDOW).await;
            drop(daemon);
        });
        assert_eq!(peer.closed_by(ended + WINDOW).await, None, "late");
        assert!(until(|| peer.transport_closed().is_some()).await);
        assert_eq!(peer.closed_by(ended + WINDOW).await, None, "still late");

        // Half the window after the end: counted, at the time it was seen.
        let (peer, daemon) = established().await;
        let ended = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(WINDOW / 2).await;
            drop(daemon);
        });
        let at = peer.closed_by(ended + WINDOW).await.expect("in time");
        assert!(at >= ended + WINDOW / 2 && at <= ended + WINDOW, "{at:?}");
    }

    /// The harness's own close is not the daemon closing the connection.
    #[tokio::test]
    async fn the_harness_closing_is_not_counted() {
        let (mut peer, _daemon) = established().await;
        peer.close().await;
        assert!(peer.transport_closed().is_none());
    }
}
