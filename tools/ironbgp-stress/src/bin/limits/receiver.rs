//! A light BGP receiver: one passive session, a table, and the time at which
//! things arrived. It runs on a thread of its own in the harness process.
//!
//! **Why not BIRD.** `capacity` uses BIRD, and that is better evidence that a
//! real implementation accepts what ironbgpd sends. But BIRD can't be told to
//! read slowly or to stop reading, its table can only be compared by printing
//! it, and timing a change means polling its CLI, which costs it CPU. This
//! receiver does what a router's session does up to the point of installing a
//! route, and nothing more, so that ironbgpd gives out first.
//!
//! **What that costs the evidence.** The decoder ([`wire`]) is
//! written from the RFCs and shares nothing with ironbgp's, but both have the
//! same authors. Agreement with BIRD, FRR and other implementations is shown by
//! `capacity`, the interop suite and the lab, not here.
//!
//! **Times.** A route's arrival is when the read that brought its UPDATE's last
//! octet returned: after it left the daemon, the kernel and any queue in front
//! of this thread. If this thread is the slow part, times are too long, never
//! too short; [`Counters::busy`] tells.

use std::{
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{Notify, mpsc, oneshot, watch},
    time::{Instant as TokioInstant, sleep_until},
};

use crate::{
    wire::{self, Attributes, Prefix},
    workload::Afi,
};

/// How the receiver reads its session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    /// As fast as it can.
    Full,
    /// At most this many octets a second.
    Slow(u32),
    /// Not at all, until told otherwise or the session ends: the next one is
    /// read in full, as after a router's restart. With `keepalives` it still sends its own, as a router whose
    /// input is blocked may; without, it is silent, as a hung one is.
    Stopped { keepalives: bool },
}

/// A fault to inject, for the negative controls: the receiver acts as if the
/// daemon had not sent it one route's announcement or withdrawal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    pub lose: Option<Prefix>,
    pub keep: Option<Prefix>,
}

pub struct Config {
    pub address: SocketAddr,
    pub asn: u32,
    pub afi: Afi,
    pub hold_secs: u16,
    /// The socket's receive buffer, in octets: how much the daemon can send
    /// into a receiver that has stopped reading.
    pub receive_buffer: u32,
    pub faults: Faults,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionChange {
    Established,
    /// The session ended because of this.
    Ended(String),
}

#[derive(Clone, Debug)]
pub struct SessionEvent {
    pub at: Instant,
    pub change: SessionChange,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    pub updates: u64,
    pub announced: u64,
    pub withdrawn: u64,
    pub end_of_rib: u64,
    /// Time spent on what was read, rather than waiting for more.
    pub busy: Duration,
}

/// What the table must become, to tell when it first did: the number of
/// routes and the sum of their [`Digest`]s. The exact comparison is made
/// later, by `Ledger::compare`; this only says when to make it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub routes: usize,
    pub digest: u64,
}

/// Hashes a route with its attributes, with keys fixed for the process.
#[derive(Clone, Default)]
pub struct Digest(std::hash::RandomState);

impl Digest {
    pub fn attributes(&self, a: &Attributes) -> u64 {
        self.0.hash_one(a)
    }

    pub fn route(&self, p: &Prefix, attributes: u64) -> u64 {
        let mut h = self.0.build_hasher();
        p.hash(&mut h);
        h.write_u64(attributes);
        h.finish()
    }
}

/// What a watched route did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    At(Instant),
    /// The session ended first, and the route with it.
    SessionLost,
}

#[derive(Default)]
pub struct State {
    /// The Hold Time in force: the smaller of the two offered (RFC 4271 §4.2).
    pub hold: Duration,
    /// When the daemon was last sent something that restarts its Hold Timer.
    pub last_sent: Option<Instant>,
    /// Each route held, with the index of its attributes.
    pub table: HashMap<Prefix, u16>,
    /// Every set of attributes seen, and its digest.
    attributes: Vec<(Attributes, u64)>,
    digest: u64,
    target: Option<Target>,
    /// When the table came to equal the target.
    reached: Option<Instant>,
    /// When a route last changed.
    pub changed: Option<Instant>,
    pub sessions: Vec<SessionEvent>,
    pub counters: Counters,
    /// The sender's address on the current session.
    pub peer: Option<IpAddr>,
    awaited: HashMap<(Prefix, bool), oneshot::Sender<Seen>>,
}

impl State {
    pub fn attributes(&self) -> impl Iterator<Item = &Attributes> {
        self.attributes.iter().map(|(a, _)| a)
    }

    /// Why each session that ended did.
    pub fn ends(&self) -> Vec<String> {
        let ends = self.sessions.iter().filter_map(|e| match &e.change {
            SessionChange::Ended(why) => Some(why.clone()),
            SessionChange::Established => None,
        });
        ends.collect()
    }

    /// When the table came to equal the target set by [`Receiver::aim`].
    pub fn reached(&self) -> Option<Instant> {
        self.reached
    }

    fn intern(&mut self, hasher: &Digest, a: Attributes) -> Result<u16, String> {
        if let Some(i) = self.attributes.iter().position(|(x, _)| *x == a) {
            return Ok(u16::try_from(i).expect("bounded below"));
        }
        let i = u16::try_from(self.attributes.len()).map_err(|_| "65,536 attribute sets")?;
        let digest = hasher.attributes(&a);
        self.attributes.push((a, digest));
        Ok(i)
    }

    /// Puts `to` (or nothing) in the table for `p`.
    fn set(&mut self, hasher: &Digest, p: Prefix, to: Option<u16>) {
        let old = match to {
            Some(a) => self.table.insert(p, a),
            None => self.table.remove(&p),
        };
        let digest = |a: u16| hasher.route(&p, self.attributes[usize::from(a)].1);
        let (minus, plus) = (old.map_or(0, digest), to.map_or(0, digest));
        self.digest = self.digest.wrapping_sub(minus).wrapping_add(plus);
    }

    fn check_target(&mut self, at: Instant) {
        let now = Target {
            routes: self.table.len(),
            digest: self.digest,
        };
        if self.reached.is_none() && self.target == Some(now) {
            self.reached = Some(at);
        }
    }

    /// Takes in one UPDATE that was complete at `at`. RFC 4271 §4.3: a prefix
    /// both withdrawn and announced in one UPDATE is announced.
    fn apply(
        &mut self,
        hasher: &Digest,
        u: wire::Update,
        at: Instant,
        faults: Faults,
    ) -> Result<(), String> {
        self.counters.updates += 1;
        self.counters.end_of_rib += u64::from(u.end_of_rib);
        self.counters.withdrawn += u.withdrawn.len() as u64;
        self.counters.announced += u.announced.len() as u64;
        if u.withdrawn.is_empty() && u.announced.is_empty() {
            return Ok(());
        }
        for p in u.withdrawn {
            if faults.keep != Some(p) {
                self.set(hasher, p, None);
                self.tell(p, false, Seen::At(at));
            }
        }
        if !u.announced.is_empty() {
            let a = self.intern(hasher, u.attributes)?;
            for p in u.announced {
                if faults.lose != Some(p) {
                    self.set(hasher, p, Some(a));
                    self.tell(p, true, Seen::At(at));
                }
            }
        }
        self.changed = Some(at);
        Ok(())
    }

    fn tell(&mut self, p: Prefix, present: bool, seen: Seen) {
        if !self.awaited.is_empty()
            && let Some(tx) = self.awaited.remove(&(p, present))
        {
            let _ = tx.send(seen);
        }
    }

    /// The session ended: its routes go (RFC 4271 §8.2.2, and no Graceful
    /// Restart was offered). Whoever waits for a withdrawal will not see one.
    fn lose_session(&mut self, cause: String, at: Instant) {
        self.table = HashMap::new();
        self.digest = 0;
        self.changed = Some(at);
        self.sessions.push(SessionEvent {
            at,
            change: SessionChange::Ended(cause),
        });
        let gone: Vec<_> = self.awaited.keys().filter(|k| !k.1).copied().collect();
        for (p, present) in gone {
            self.tell(p, present, Seen::SessionLost);
        }
    }
}

struct Shared {
    state: Mutex<State>,
    hasher: Digest,
    /// Told after anything in `state` changed.
    news: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the receiver panicked")
    }
}

pub struct Receiver {
    /// Where it listens.
    #[cfg_attr(not(test), allow(dead_code))]
    address: SocketAddr,
    shared: Arc<Shared>,
    reading: watch::Sender<Reading>,
    reset: mpsc::UnboundedSender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

impl Receiver {
    /// Starts listening. Returns once the port is bound.
    pub async fn start(config: Config) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            hasher: Digest::default(),
            news: Notify::new(),
        });
        let (reading, reading_rx) = watch::channel(Reading::Full);
        let (reset, reset_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = oneshot::channel();
        let (bound, bound_rx) = oneshot::channel();
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("receiver".into())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime");
                    let mut task = Task {
                        config,
                        shared,
                        reading: reading_rx,
                        reset: reset_rx,
                    };
                    runtime.block_on(async {
                        let listener = match task.listen() {
                            Ok(l) => l,
                            Err(e) => {
                                let _ = bound.send(Err(format!("receiver: {e}")));
                                return;
                            }
                        };
                        let _ = bound.send(listener.local_addr().map_err(|e| e.to_string()));
                        tokio::select! {
                            () = task.serve(listener) => {}
                            _ = stop_rx => {}
                        }
                    });
                })
                .map_err(|e| format!("receiver thread: {e}"))?
        };
        let address = bound_rx.await.map_err(|_| "the receiver died at start")??;
        Ok(Self {
            address,
            shared,
            reading,
            reset,
            thread: Some(thread),
            stop: Mutex::new(Some(stop)),
        })
    }

    /// The state, locked: ask for it once in a statement. A second guard taken
    /// while the first lives would wait for ever.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }

    pub fn hasher(&self) -> &Digest {
        &self.shared.hasher
    }

    pub fn read(&self, how: Reading) {
        self.reading.send_replace(how);
    }

    /// Ends the session with a Cease / Administrative Reset (RFC 4486 §4).
    pub fn reset(&self) {
        let _ = self.reset.send(());
    }

    /// The next time `p` is announced (`present`) or withdrawn. Ask before
    /// sending the request that causes it.
    pub fn next(&self, p: Prefix, present: bool) -> oneshot::Receiver<Seen> {
        let (tx, rx) = oneshot::channel();
        self.shared.lock().awaited.insert((p, present), tx);
        rx
    }

    /// Sets what the table must become. If it already is, it became so at its
    /// last change, or now if there was none.
    pub fn aim(&self, target: Target) {
        let mut s = self.shared.lock();
        s.target = Some(target);
        s.reached = None;
        let at = s.changed.unwrap_or_else(Instant::now);
        s.check_target(at);
    }

    /// Waits until `ok` holds for the state, which is looked at after every
    /// change, or until `deadline`; returns whether it came to hold.
    pub async fn until(&self, deadline: Instant, mut ok: impl FnMut(&State) -> bool) -> bool {
        loop {
            let news = self.shared.news.notified();
            if ok(&self.shared.lock()) {
                return true;
            }
            if tokio::time::timeout_at(deadline.into(), news)
                .await
                .is_err()
            {
                return ok(&self.shared.lock());
            }
        }
    }

    /// Ends the receiver's thread; before it is dropped, only for a negative
    /// control.
    pub fn end(&self) {
        drop(self.stop.lock().expect("held for this only").take());
    }

    /// Whether the receiver's thread is still running.
    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.end();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The segment size the receiver asks for (RFC 9293 §3.7.1), that of a 1,500
/// octet MTU. Loopback's is 65,483, near the size of the receive buffer: Linux
/// then held back the window update after a pause, to avoid small segments, and
/// the daemon's data waited up to 5 s for TCP's next window probe.
const ETHERNET_MSS: u32 = 1460;

struct Task {
    config: Config,
    shared: Arc<Shared>,
    reading: watch::Receiver<Reading>,
    reset: mpsc::UnboundedReceiver<()>,
}

impl Task {
    fn listen(&self) -> io::Result<TcpListener> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        // Inherited by the accepted connection, whose window it bounds.
        socket.set_recv_buffer_size(self.config.receive_buffer)?;
        socket2::SockRef::from(&socket).set_tcp_mss(ETHERNET_MSS)?;
        socket.bind(self.config.address)?;
        socket.listen(8)
    }

    /// Takes one connection after another, for ever.
    async fn serve(&mut self, listener: TcpListener) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            // Asked for while there was no session.
            while self.reset.try_recv().is_ok() {}
            let mut session = Session {
                stream,
                buf: Vec::with_capacity(1 << 18),
                established: false,
            };
            let cause = session.run(self).await;
            // A connection that never became a session is not one lost.
            if session.established {
                self.shared.lock().lose_session(cause, Instant::now());
                self.shared.news.notify_waiters();
            }
        }
    }
}

struct Session {
    stream: TcpStream,
    /// Read and not yet decoded: less than one message between reads.
    buf: Vec<u8>,
    established: bool,
}

enum Input {
    Data(usize),
    Closed(String),
}

impl Session {
    async fn send(&mut self, m: &[u8]) -> Result<(), String> {
        let sent = self.stream.write_all(m).await;
        sent.map_err(|e| format!("write: {e}"))
    }

    /// Reads once, no sooner than `from`, at most `max` octets.
    async fn input(stream: &mut TcpStream, buf: &mut Vec<u8>, from: Instant, max: usize) -> Input {
        sleep_until(from.into()).await;
        let start = buf.len();
        buf.reserve(max);
        match (&mut *stream).take(max as u64).read_buf(buf).await {
            Ok(0) => Input::Closed("connection closed".into()),
            Ok(_) => Input::Data(buf.len() - start),
            Err(e) => Input::Closed(format!("connection lost ({e})")),
        }
    }

    /// Runs the session to its end and returns why it ended.
    async fn run(&mut self, t: &mut Task) -> String {
        match self.drive(t).await {
            Ok(cause) | Err(cause) => cause,
        }
    }

    async fn drive(&mut self, t: &mut Task) -> Result<String, String> {
        const CHUNK: usize = 1 << 18;
        const SLOW_CHUNK: u32 = 4096;
        let c = &t.config;
        let IpAddr::V4(id) = c.address.ip() else {
            return Err("the session runs over IPv4".into());
        };
        let _ = self.stream.set_nodelay(true);
        self.send(&wire::open(c.asn, c.hold_secs, id, c.afi))
            .await?;
        let mut hold = Duration::from_secs(u64::from(c.hold_secs));
        let mut keepalive_at = Instant::now() + hold;
        // When the last message came, or when reading was resumed.
        let mut heard = Instant::now();
        let mut read_from = heard;
        let mut how = *t.reading.borrow_and_update();
        if matches!(how, Reading::Stopped { .. }) {
            how = Reading::Full;
        }
        loop {
            let (max, rate) = match how {
                Reading::Slow(rate) => (SLOW_CHUNK.min(rate).max(1), Some(rate.max(1))),
                _ => (u32::try_from(CHUNK).expect("small"), None),
            };
            let stopped = matches!(how, Reading::Stopped { .. });
            // A KEEPALIVE that falls due meanwhile is sent on resuming: waiting
            // for the next would add a third of the Hold Time to the silence.
            let silent = how == Reading::Stopped { keepalives: false };
            tokio::select! {
                Some(()) = t.reset.recv() => {
                    // Cease (6), Administrative Reset (4): RFC 4486 §4.
                    let _ = self.send(&wire::message(wire::NOTIFICATION, &[6, 4])).await;
                    return Ok("reset by the harness".into());
                }
                _ = t.reading.changed() => {
                    how = *t.reading.borrow_and_update();
                    if stopped {
                        heard = Instant::now();
                    }
                }
                () = sleep_until(TokioInstant::from_std(keepalive_at)), if !silent => {
                    keepalive_at = Instant::now() + hold / 3;
                    if self.established {
                        self.send(&wire::message(wire::KEEPALIVE, &[])).await?;
                        t.shared.lock().last_sent = Some(Instant::now());
                    }
                }
                // RFC 4271 §6.5, for the daemon's KEEPALIVEs.
                () = sleep_until((heard + hold).into()), if !stopped => {
                    let _ = self.send(&wire::message(wire::NOTIFICATION, &[4, 0])).await;
                    return Ok(format!("nothing heard from the daemon for {hold:?}"));
                }
                input = Self::input(&mut self.stream, &mut self.buf, read_from, max as usize),
                    if !stopped =>
                {
                    let at = Instant::now();
                    let n = match input {
                        Input::Data(n) => n,
                        Input::Closed(why) => return Ok(why),
                    };
                    if let Some(rate) = rate {
                        let n = u32::try_from(n).expect("at most a chunk");
                        read_from = at + Duration::from_secs(1) * n / rate;
                    }
                    heard = at;
                    let negotiated = self.decode(t, at)?;
                    if let Some(negotiated) = negotiated {
                        hold = negotiated;
                        keepalive_at = at + hold / 3;
                        self.send(&wire::message(wire::KEEPALIVE, &[])).await?;
                        t.shared.lock().last_sent = Some(Instant::now());
                    }
                }
            }
        }
    }

    /// Decodes every whole message in the buffer, all of them complete at
    /// `at`. Returns the Hold Time in force if the daemon's OPEN was among them.
    fn decode(&mut self, t: &Task, at: Instant) -> Result<Option<Duration>, String> {
        let mut hold = None;
        let mut from = 0;
        let mut s = t.shared.lock();
        while let Some((kind, len)) = wire::header(&self.buf[from..])? {
            let Some(m) = self.buf.get(from..from + len) else {
                break;
            };
            let body = &m[wire::HEADER..];
            match kind {
                wire::OPEN => {
                    // RFC 4271 §4.2: the smaller of the two.
                    let secs = wire::open_hold_time(body)?.min(t.config.hold_secs);
                    s.hold = Duration::from_secs(u64::from(secs));
                    hold = Some(s.hold);
                }
                wire::KEEPALIVE if !self.established => {
                    self.established = true;
                    s.peer = self.stream.peer_addr().ok().map(|a| a.ip());
                    s.sessions.push(SessionEvent {
                        at,
                        change: SessionChange::Established,
                    });
                }
                wire::KEEPALIVE => {}
                wire::UPDATE if self.established => {
                    let u = wire::update(body, t.config.afi)
                        .map_err(|e| format!("unreadable UPDATE: {e}"))?;
                    s.apply(&t.shared.hasher, u, at, t.config.faults)?;
                }
                wire::NOTIFICATION => {
                    let code = body.first_chunk::<2>().ok_or("NOTIFICATION cut short")?;
                    return Err(format!("NOTIFICATION {}/{}", code[0], code[1]));
                }
                other => return Err(format!("unexpected message of type {other}")),
            }
            from += len;
        }
        s.check_target(at);
        s.counters.busy += at.elapsed();
        drop(s);
        self.buf.drain(..from);
        t.shared.news.notify_waiters();
        Ok(hold)
    }
}

/// The receiver's own identifier and address, for `Config::address`.
pub fn loopback(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::new(127, 0, 0, last), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A speaker that says only what the test has it say.
    struct Speaker(TcpStream);

    impl Speaker {
        async fn send(&mut self, kind: u8, body: &[u8]) {
            self.0.write_all(&wire::message(kind, body)).await.unwrap();
        }

        /// The next message that is not a KEEPALIVE.
        async fn hear(&mut self) -> (u8, Vec<u8>) {
            loop {
                let mut head = [0; wire::HEADER];
                self.0.read_exact(&mut head).await.unwrap();
                let (kind, len) = wire::header(&head).unwrap().unwrap();
                let mut body = vec![0; len - wire::HEADER];
                self.0.read_exact(&mut body).await.unwrap();
                if kind != wire::KEEPALIVE {
                    return (kind, body);
                }
            }
        }
    }

    const SOON: Duration = Duration::from_secs(20);

    async fn session(hold_secs: u16, faults: Faults) -> (Receiver, Speaker) {
        let receiver = Receiver::start(Config {
            address: loopback(1, 0),
            asn: 65_101,
            afi: Afi::Ipv4,
            hold_secs,
            receive_buffer: 1 << 16,
            faults,
        })
        .await
        .unwrap();
        let speaker = connect(&receiver, hold_secs).await;
        (receiver, speaker)
    }

    async fn connect(receiver: &Receiver, hold_secs: u16) -> Speaker {
        let mut s = Speaker(TcpStream::connect(receiver.address).await.unwrap());
        assert_eq!(s.hear().await.0, wire::OPEN);
        let open = wire::open(65_002, hold_secs, Ipv4Addr::LOCALHOST, Afi::Ipv4);
        s.0.write_all(&open).await.unwrap();
        s.send(wire::KEEPALIVE, &[]).await;
        s
    }

    /// 203.0.113.`n`/32, with ORIGIN IGP, an empty `AS_PATH` and `NEXT_HOP`
    /// 192.0.2.1, announced.
    fn announce(n: u8) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 14, 0x40, 1, 1, 0, 0x40, 2, 0];
        b.extend([0x40, 3, 4, 192, 0, 2, 1, 32, 203, 0, 113, n]);
        b
    }

    fn withdraw(n: u8) -> Vec<u8> {
        vec![0, 5, 32, 203, 0, 113, n, 0, 0]
    }

    fn route(n: u8) -> Prefix {
        (IpAddr::from([203, 0, 113, n]), 32)
    }

    async fn holds(r: &Receiver, want: &[u8]) -> bool {
        let want: Vec<Prefix> = want.iter().map(|n| route(*n)).collect();
        r.until(Instant::now() + SOON, |s| {
            s.table.len() == want.len() && want.iter().all(|p| s.table.contains_key(p))
        })
        .await
    }

    fn ends(r: &Receiver) -> Vec<String> {
        r.state().ends()
    }

    async fn ended(r: &Receiver) -> bool {
        let last = |s: &State| {
            s.sessions
                .last()
                .is_some_and(|e| e.change != SessionChange::Established)
        };
        r.until(Instant::now() + SOON, last).await
    }

    #[tokio::test]
    async fn the_table_follows_announcements_and_withdrawals() {
        let (r, mut s) = session(30, Faults::default()).await;
        let came = r.next(route(1), true);
        let went = r.next(route(1), false);
        s.send(wire::UPDATE, &announce(1)).await;
        s.send(wire::UPDATE, &announce(2)).await;
        assert!(holds(&r, &[1, 2]).await);
        assert_eq!(r.state().hold, Duration::from_secs(30));
        s.send(wire::UPDATE, &withdraw(1)).await;
        assert!(holds(&r, &[2]).await);
        let (Seen::At(a), Seen::At(b)) = (came.await.unwrap(), went.await.unwrap()) else {
            panic!("the session held");
        };
        assert!(a <= b);
        assert_eq!(r.state().peer, Some(Ipv4Addr::LOCALHOST.into()));
        let mss = socket2::SockRef::from(&s.0).tcp_mss().unwrap();
        assert!(
            mss <= ETHERNET_MSS,
            "the daemon may send {mss} octets at once"
        );
    }

    /// The target is met by the same routes with the same attributes, and not
    /// by as many routes of which one differs.
    #[tokio::test]
    async fn the_target_is_met_by_exactly_the_routes_it_stands_for() {
        let (r, mut s) = session(30, Faults::default()).await;
        let attributes = wire::update(&announce(1), Afi::Ipv4).unwrap().attributes;
        let d = r.hasher().attributes(&attributes);
        let digest = |routes: &[u8]| {
            let each = routes.iter().map(|n| r.hasher().route(&route(*n), d));
            each.fold(0, u64::wrapping_add)
        };
        r.aim(Target {
            routes: 2,
            digest: digest(&[1, 3]),
        });
        s.send(wire::UPDATE, &announce(1)).await;
        s.send(wire::UPDATE, &announce(2)).await;
        assert!(holds(&r, &[1, 2]).await);
        assert_eq!(r.state().reached(), None);
        s.send(wire::UPDATE, &withdraw(2)).await;
        s.send(wire::UPDATE, &announce(3)).await;
        let met = r.until(Instant::now() + SOON, |s| s.reached().is_some());
        assert!(met.await);
        // Aimed at again, it was already there at its last change.
        let last = r.state().changed;
        r.aim(Target {
            routes: 2,
            digest: digest(&[3, 1]),
        });
        assert_eq!(r.state().reached(), last);
    }

    #[tokio::test]
    async fn a_session_end_empties_the_table_and_gives_its_cause() {
        let (r, mut s) = session(30, Faults::default()).await;
        s.send(wire::UPDATE, &announce(1)).await;
        assert!(holds(&r, &[1]).await);
        let went = r.next(route(1), false);
        s.send(wire::NOTIFICATION, &[6, 2]).await;
        assert!(ended(&r).await);
        assert_eq!(ends(&r), ["NOTIFICATION 6/2"]);
        assert!(r.state().table.is_empty());
        assert_eq!(went.await, Ok(Seen::SessionLost));

        // The next session is a new one; this one is cut without a word.
        let mut s = connect(&r, 30).await;
        s.send(wire::UPDATE, &announce(2)).await;
        assert!(holds(&r, &[2]).await);
        drop(s);
        assert!(ended(&r).await);
        assert_eq!(ends(&r).len(), 2);

        // And this one is reset by the harness, with a Cease.
        let mut s = connect(&r, 30).await;
        s.send(wire::UPDATE, &announce(2)).await;
        assert!(holds(&r, &[2]).await);
        r.reset();
        assert_eq!(s.hear().await, (wire::NOTIFICATION, vec![6, 4]));
        assert!(ended(&r).await);
        assert_eq!(ends(&r)[2], "reset by the harness");
    }

    #[tokio::test]
    async fn an_update_it_cannot_read_ends_the_session() {
        let (r, mut s) = session(30, Faults::default()).await;
        s.send(wire::UPDATE, &announce(1)).await;
        assert!(holds(&r, &[1]).await);
        s.send(wire::UPDATE, &[0, 2, 33, 1, 0, 0]).await;
        assert!(ended(&r).await);
        assert_eq!(ends(&r), ["unreadable UPDATE: prefix of length 33"]);
    }

    /// While it is stopped, nothing is taken in, and a daemon it isn't
    /// listening to is not taken for silent. Afterwards all of it is there.
    #[tokio::test]
    async fn a_stopped_receiver_takes_nothing_in_until_it_reads_again() {
        let (r, mut s) = session(3, Faults::default()).await;
        s.send(wire::UPDATE, &announce(1)).await;
        assert!(holds(&r, &[1]).await);
        r.read(Reading::Stopped { keepalives: true });
        // Answered by a KEEPALIVE only the running loop sends: it has seen
        // the change of reading by then, since that is what it selects on.
        let mut head = [0; wire::HEADER];
        for _ in 0..2 {
            s.0.read_exact(&mut head).await.unwrap();
        }
        s.send(wire::UPDATE, &announce(2)).await;
        // Longer than the Hold Time of 3 s.
        let until = Instant::now() + Duration::from_secs(4);
        assert!(!r.until(until, |s| s.table.len() > 1).await);
        assert_eq!(ends(&r), Vec::<String>::new());
        r.read(Reading::Full);
        assert!(holds(&r, &[1, 2]).await);
    }

    #[tokio::test]
    async fn a_stop_ends_with_its_session() {
        let (r, mut s) = session(30, Faults::default()).await;
        s.send(wire::UPDATE, &announce(1)).await;
        assert!(holds(&r, &[1]).await);
        r.read(Reading::Stopped { keepalives: true });
        r.reset();
        assert!(ended(&r).await);
        let mut s = connect(&r, 30).await;
        s.send(wire::UPDATE, &announce(2)).await;
        assert!(holds(&r, &[2]).await);
    }

    /// With a Hold Time of 15 s a KEEPALIVE is due every 5 s. One falls due
    /// during 6 s of silence; left to the next, it would come at 10 s.
    #[tokio::test]
    async fn a_receiver_that_was_silent_sends_the_overdue_keepalive_at_once() {
        let (r, mut s) = session(15, Faults::default()).await;
        s.send(wire::UPDATE, &announce(1)).await;
        assert!(holds(&r, &[1]).await);
        r.read(Reading::Stopped { keepalives: false });
        // What it sent before: the KEEPALIVE that answered the OPEN.
        let mut head = [0; wire::HEADER];
        s.0.read_exact(&mut head).await.unwrap();
        let next = s.0.read_exact(&mut head);
        tokio::pin!(next);
        let silence = tokio::time::timeout(Duration::from_secs(6), &mut next).await;
        assert!(silence.is_err(), "it was to be silent");
        r.read(Reading::Full);
        let resumed = tokio::time::timeout(Duration::from_secs(3), next).await;
        assert!(resumed.is_ok(), "no KEEPALIVE on resuming");
    }

    #[tokio::test]
    async fn a_silent_daemon_is_noticed_at_the_hold_time() {
        let (r, mut s) = session(3, Faults::default()).await;
        assert_eq!(s.hear().await, (wire::NOTIFICATION, vec![4, 0]));
        assert!(ended(&r).await);
        assert_eq!(ends(&r), ["nothing heard from the daemon for 3s"]);
    }

    #[tokio::test]
    async fn the_faults_lose_one_route_and_keep_another() {
        let faults = Faults {
            lose: Some(route(1)),
            keep: Some(route(2)),
        };
        let (r, mut s) = session(30, faults).await;
        for n in [1, 2, 3] {
            s.send(wire::UPDATE, &announce(n)).await;
        }
        s.send(wire::UPDATE, &withdraw(2)).await;
        s.send(wire::UPDATE, &withdraw(3)).await;
        s.send(wire::UPDATE, &announce(4)).await;
        assert!(holds(&r, &[2, 4]).await);
    }
}
