//! #281, measured at the peer: while a controller loads a large origination
//! set in `OriginateRoutes` batches (and later withdraws it in
//! `WithdrawOriginatedRoutes` batches), how long does a single urgent change
//! (`OriginateRoute`, `WithdrawOriginatedRoute`) take to reach the peer's
//! wire?
//!
//! The deployment shape: one eBGP peer, up to about 2.9M IPv4 /32s, every
//! route with the same next hop and community, 4,096-octet messages. The peer
//! is this process: once the session is up, a dedicated OS thread reads the
//! TCP stream and parses each UPDATE itself (RFC 4271 §4.3: withdrawn routes,
//! path attributes skipped, NLRI), stamping it with the time the read
//! returned. A change's latency is from just before its call is sent to the
//! read that returned the UPDATE carrying its prefix in the right direction
//! (an announcement for a block, a withdrawal for an unblock). Both ends use
//! one monotonic clock, so nothing is joined across hosts or captures. The
//! daemon's own counters decide nothing here.
//!
//! The targets come from the provisional block-latency targets (a p99 of
//! 100 ms in steady state, 500 ms during a full-table send) rather than
//! from what the code does. Nothing is asserted. This is a measurement,
//! run by hand in a release build:
//!
//! ```text
//! cargo test --release -p ironbgpd --test urgent_during_batch -- --ignored --nocapture
//! ```
//!
//! Environment (all optional): `IRONBGP_281_ROUTES` (2,900,000), `IRONBGP_281_BATCH`
//! (100,000), `IRONBGP_281_INTERVAL_MS` (20, one change pair started this often),
//! `IRONBGP_281_CONCURRENCY` (256 pairs in flight at most), `IRONBGP_281_STEADY` (100
//! pairs before and after each load), `IRONBGP_281_READ_BPS` (0: the peer reads as
//! fast as it can; otherwise at most this many bytes a second, a slower
//! router), `IRONBGP_281_RCVBUF` (0: autotuned; otherwise the peer's socket
//! receive buffer in bytes), `IRONBGP_281_OUT` (a TSV of every change),
//! `IRONBGP_281_MIXED` (0; 1: every fourth batch route is a block of /30 to /24
//! around its neighbours, so that most overlap), `IRONBGP_281_RANDOM` (0; 1: the
//! batches are in no order), `IRONBGP_281_STORE` (0; 1: `forwarding_state_after_crash` on, so every
//! change also goes to the originated-route store, and the store's metrics
//! are printed at the end). The daemon's peak memory after each load is
//! printed too; with a slow peer, most of the load is then pending.

mod common;

use std::collections::HashMap;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use ironbgp_client::{DaemonClient as _, types::SessionState};
use prost::Message as _;
use prost::bytes::{Buf as _, BufMut as _};

// ── Workload ────────────────────────────────────────────────────────────────

/// The batch routes: /32s from 10.0.0.0 up.
const BATCH_BASE: u32 = 0x0a00_0000;
/// The single changes: /32s from 198.18.0.0/15 (RFC 2544), disjoint from the
/// batches.
const SINGLE_BASE: u32 = 0xc612_0000;
const SINGLE_SPAN: u32 = 1 << 17;
/// 64496:666, a documentation AS (RFC 5398).
const COMMUNITY: u32 = (64_496 << 16) | 0x029a;
const NEXT_HOP: &str = "192.0.2.1";

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .map_or(default, |v| v.replace('_', "").parse().expect(name))
}

#[derive(Clone, PartialEq, prost::Message)]
struct Entry {
    #[prost(string, tag = "1")]
    prefix: String,
    #[prost(string, tag = "2")]
    next_hop: String,
    #[prost(uint32, repeated, tag = "4")]
    communities: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Batch {
    #[prost(message, repeated, tag = "1")]
    routes: Vec<Entry>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Prefixes {
    #[prost(string, repeated, tag = "1")]
    prefixes: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct One {
    #[prost(string, tag = "1")]
    prefix: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Count {
    #[prost(uint32, tag = "1")]
    count: u32,
}

fn slash32(a: u32) -> String {
    format!("{}/32", Ipv4Addr::from(a))
}

fn entry(a: u32) -> Entry {
    entry_for(slash32(a))
}

fn entry_for(prefix: String) -> Entry {
    Entry {
        prefix,
        next_hop: NEXT_HOP.to_owned(),
        communities: vec![COMMUNITY],
    }
}

/// The batch routes, in the order they are sent. Each is a different prefix: a
/// shorter one starts at its own index.
fn batch_prefixes(routes: u32, mixed: bool, random: bool) -> Vec<String> {
    // A step without a common factor with `routes` visits each index once.
    let gcd = |mut a: u64, mut b: u64| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let n = u64::from(routes);
    let step = if random {
        (n * 618 / 1000..=n)
            .find(|&s| s > 0 && gcd(s, n) == 1)
            .unwrap_or(1)
    } else {
        1
    };
    (0..n)
        .map(|k| {
            let i = u32::try_from(k * step % n).unwrap();
            let shorter = if mixed && i.is_multiple_of(4) {
                i.trailing_zeros().min(8)
            } else {
                0
            };
            format!("{}/{}", Ipv4Addr::from(BATCH_BASE + i), 32 - shorter)
        })
        .collect()
}

// ── gRPC, as bytes ──────────────────────────────────────────────────────────

const ORIGINATE_ROUTES: &str = "/ironbgp.v1.OriginationService/OriginateRoutes";
const WITHDRAW_ROUTES: &str = "/ironbgp.v1.OriginationService/WithdrawOriginatedRoutes";
const ORIGINATE_ROUTE: &str = "/ironbgp.v1.OriginationService/OriginateRoute";
const WITHDRAW_ROUTE: &str = "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute";

#[derive(Clone, Copy, Default)]
struct Raw;

impl tonic::codec::Codec for Raw {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Raw;
    type Decoder = Raw;
    fn encoder(&mut self) -> Raw {
        Raw
    }
    fn decoder(&mut self) -> Raw {
        Raw
    }
}

impl tonic::codec::Encoder for Raw {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn encode(
        &mut self,
        item: Vec<u8>,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), tonic::Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl tonic::codec::Decoder for Raw {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Vec<u8>>, tonic::Status> {
        let mut bytes = vec![0; src.remaining()];
        src.copy_to_slice(&mut bytes);
        Ok(Some(bytes))
    }
}

type Grpc = tonic::client::Grpc<tonic::transport::Channel>;

async fn connect(port: u16) -> Grpc {
    let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    tonic::client::Grpc::new(channel)
        .max_decoding_message_size(usize::MAX)
        .max_encoding_message_size(usize::MAX)
}

async fn unary(grpc: &mut Grpc, method: &'static str, request: Vec<u8>) -> Vec<u8> {
    grpc.ready().await.unwrap();
    grpc.unary(
        tonic::Request::new(request),
        http::uri::PathAndQuery::from_static(method),
        Raw,
    )
    .await
    .unwrap_or_else(|s| panic!("{method}: {s:?}"))
    .into_inner()
}

// ── The peer's wire ─────────────────────────────────────────────────────────

/// When an announcement and a withdrawal of a prefix were first read.
type Seen = (Option<Instant>, Option<Instant>);

/// What the peer read, as it read it.
#[derive(Default)]
struct Wire {
    /// Per single-change prefix: when an announcement and a withdrawal of it
    /// were first read.
    singles: Mutex<HashMap<u32, Seen>>,
    /// Batch prefixes announced and withdrawn, counted per NLRI read.
    batch_announced: AtomicU64,
    batch_withdrawn: AtomicU64,
    updates: AtomicU64,
    /// Set when the reader stops, with why.
    ended: Mutex<Option<String>>,
    /// Bumped after each UPDATE that carried a single-change prefix.
    tick: tokio::sync::watch::Sender<u64>,
}

/// IPv4 prefixes in an NLRI field (RFC 4271 §4.3: length in bits, then the
/// fewest octets that hold it), each passed to `f` with its length.
fn prefixes(mut field: &[u8], mut f: impl FnMut(u32, u8)) {
    while let Some((&bits, rest)) = field.split_first() {
        let octets = usize::from(bits).div_ceil(8);
        let mut a = [0_u8; 4];
        a[..octets].copy_from_slice(&rest[..octets]);
        f(u32::from_be_bytes(a), bits);
        field = &rest[octets..];
    }
}

impl Wire {
    fn on_update(&self, body: &[u8], at: Instant) {
        let withdrawn_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
        let withdrawn = &body[2..2 + withdrawn_len];
        let attrs_at = 2 + withdrawn_len;
        let attrs_len = usize::from(u16::from_be_bytes([body[attrs_at], body[attrs_at + 1]]));
        let nlri = &body[attrs_at + 2 + attrs_len..];
        let mut touched = false;
        let mut note = |a: u32, bits: u8, announce: bool| {
            if (SINGLE_BASE..SINGLE_BASE + SINGLE_SPAN).contains(&a) {
                assert_eq!(bits, 32, "every single change is a /32");
                let mut singles = self.singles.lock().unwrap();
                let seen = singles.entry(a).or_default();
                let slot = if announce { &mut seen.0 } else { &mut seen.1 };
                slot.get_or_insert(at);
                touched = true;
            } else if announce {
                self.batch_announced.fetch_add(1, Ordering::Relaxed);
            } else {
                self.batch_withdrawn.fetch_add(1, Ordering::Relaxed);
            }
        };
        prefixes(withdrawn, |a, b| note(a, b, false));
        prefixes(nlri, |a, b| note(a, b, true));
        self.updates.fetch_add(1, Ordering::Relaxed);
        if touched {
            self.tick.send_modify(|t| *t += 1);
        }
    }

    /// Reads BGP messages from `stream` until it ends, on this thread.
    fn read(&self, mut stream: std::net::TcpStream, mut pending: Vec<u8>, bytes_per_sec: u64) {
        let mut buf = vec![0_u8; 1 << 16];
        let started = Instant::now();
        let mut total = 0_u64;
        let why = loop {
            // Every whole message in `pending`.
            let mut at = 0;
            let now = Instant::now();
            while pending.len() - at >= 19 {
                let len = usize::from(u16::from_be_bytes([pending[at + 16], pending[at + 17]]));
                if pending.len() - at < len {
                    break;
                }
                if pending[at + 18] == 2 {
                    self.on_update(&pending[at + 19..at + len], now);
                }
                at += len;
            }
            pending.drain(..at);
            // A peer that takes in at most `bytes_per_sec` (0: as fast as
            // it can), as a slower router would: what it has not read yet
            // waits in its socket, and then in the daemon's.
            if bytes_per_sec > 0 {
                #[allow(clippy::cast_precision_loss)]
                let due = Duration::from_secs_f64(total as f64 / bytes_per_sec as f64);
                if let Some(wait) = due.checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
            match stream.read(&mut buf) {
                Ok(0) => break "the daemon closed the connection".to_owned(),
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    total += n as u64;
                }
                Err(e) => break format!("read: {e}"),
            }
        };
        *self.ended.lock().unwrap() = Some(why);
        self.tick.send_modify(|t| *t += 1);
    }

    fn seen(&self, a: u32, announce: bool) -> Option<Instant> {
        let singles = self.singles.lock().unwrap();
        let seen = singles.get(&a)?;
        if announce { seen.0 } else { seen.1 }
    }

    /// When the peer read `a` announced (or withdrawn), waiting up to `limit`.
    async fn wait(&self, a: u32, announce: bool, limit: Duration) -> Instant {
        let mut rx = self.tick.subscribe();
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(t) = self.seen(a, announce) {
                return t;
            }
            if let Some(why) = self.ended.lock().unwrap().clone() {
                panic!("{}: the session ended: {why}", slash32(a));
            }
            if tokio::time::timeout_at(deadline, rx.changed())
                .await
                .is_err()
            {
                panic!(
                    "{} not {} at the peer within {limit:?}",
                    slash32(a),
                    if announce { "announced" } else { "withdrawn" }
                );
            }
        }
    }
}

/// Starts a daemon with one eBGP peer at 127.0.0.31, establishes the session,
/// and hands the connection to a reader thread that keeps reading it, with
/// KEEPALIVEs sent every 10 s (the peer's hold time is 90 s).
async fn daemon_and_peer() -> (Site, Daemon, Arc<Wire>) {
    let address = Ipv4Addr::new(127, 0, 0, 31);
    // `IRONBGP_281_RCVBUF`: the peer's socket receive buffer, inherited by the
    // accepted connection (0: the kernel's autotuning).
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    let rcvbuf = u32::try_from(env_or("IRONBGP_281_RCVBUF", 0)).unwrap();
    if rcvbuf > 0 {
        socket.set_recv_buffer_size(rcvbuf).unwrap();
    }
    socket.bind((address, 0).into()).unwrap();
    let listener = socket.listen(16).unwrap();
    let peer = FakePeer(Arc::new(listener));
    let mut site =
        Site::new(peer.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""));
    site.choose_metrics_port = true;
    site.log_filter = "warn,ironbgpd=info";
    // `IRONBGP_281_STORE=1`: `forwarding_state_after_crash` on (the pilot's
    // setting), with the other settings its validation asks for, so every
    // change also goes to the originated-route store (ADR-073).
    if env_or("IRONBGP_281_STORE", 0) == 1 {
        site.graceful_restart_time = 300;
        site.daemon_lines = "replay_timeout = 60\nfib_install = false\n\
                             shutdown_mode = \"retain\"\nforwarding_state_after_crash = true\n"
            .into();
    }
    let mut daemon = site.start().await;
    if env_or("IRONBGP_281_STORE", 0) == 1 {
        // The store requires `replay_timeout`, which holds every session
        // until the controller has replayed: here, nothing to replay.
        let (instance, routes) = daemon.originated().await;
        assert!(
            routes.is_empty(),
            "a fresh store holds {} routes",
            routes.len()
        );
        daemon.client.complete_replay(&instance).await.unwrap();
    }
    let session = peer.accept().await;
    let parts = session.reader.into_parts();
    let pending = parts.read_buf.to_vec();
    let stream = parts
        .io
        .reunite(session.writer.into_inner())
        .unwrap()
        .into_std()
        .unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut keepalives = stream.try_clone().unwrap();
    std::thread::spawn(move || {
        use std::io::Write as _;
        let mut keepalive = vec![0xff_u8; 16];
        keepalive.extend([0, 19, 4]);
        while keepalives.write_all(&keepalive).is_ok() {
            std::thread::sleep(Duration::from_secs(10));
        }
    });
    let (tick, _) = tokio::sync::watch::channel(0);
    let wire = Arc::new(Wire {
        tick,
        ..Wire::default()
    });
    std::thread::spawn({
        let wire = Arc::clone(&wire);
        move || wire.read(stream, pending, env_or("IRONBGP_281_READ_BPS", 0))
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let up = daemon
            .client
            .list_peers()
            .await
            .unwrap()
            .into_iter()
            .any(|p| {
                p.session_state == SessionState::Established && p.address == IpAddr::V4(address)
            });
        if up {
            break;
        }
        assert!(Instant::now() < deadline, "the session never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (site, daemon, wire)
}

// ── Changes ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Block,
    Unblock,
}

/// One single change.
struct Change {
    prefix: u32,
    op: Op,
    start: Instant,
    api: Duration,
    wire: Duration,
}

/// A block and then, once the peer has it, an unblock of the same prefix.
async fn pair(mut grpc: Grpc, wire: Arc<Wire>, a: u32) -> [Change; 2] {
    const LIMIT: Duration = Duration::from_secs(120);
    let start = Instant::now();
    unary(&mut grpc, ORIGINATE_ROUTE, entry(a).encode_to_vec()).await;
    let api = start.elapsed();
    let seen = wire.wait(a, true, LIMIT).await;
    assert!(
        seen >= start,
        "{} at the peer before it was blocked",
        slash32(a)
    );
    let block = Change {
        prefix: a,
        op: Op::Block,
        start,
        api,
        wire: seen - start,
    };
    let start = Instant::now();
    unary(
        &mut grpc,
        WITHDRAW_ROUTE,
        One { prefix: slash32(a) }.encode_to_vec(),
    )
    .await;
    let api = start.elapsed();
    let seen = wire.wait(a, false, LIMIT).await;
    assert!(
        seen >= start,
        "{} withdrawn before it was unblocked",
        slash32(a)
    );
    [
        block,
        Change {
            prefix: a,
            op: Op::Unblock,
            start,
            api,
            wire: seen - start,
        },
    ]
}

struct Driver {
    grpc_port: u16,
    wire: Arc<Wire>,
    next: u32,
    interval: Duration,
    sem: Arc<tokio::sync::Semaphore>,
    set: tokio::task::JoinSet<(&'static str, [Change; 2])>,
    changes: Vec<(&'static str, Change)>,
}

impl Driver {
    /// Pairs, one started every `interval` (at most `concurrency` in flight),
    /// until `done` says to stop; each labelled `label`.
    /// Pairs, one started every `interval` (at most `concurrency` in flight),
    /// until `done` says to stop; each labelled `label`. Pairs still in
    /// flight are not waited for, so the next label's pairs start on time
    /// (no gap while a slow pair finishes); [`settle`](Self::settle) waits.
    async fn run_until(&mut self, label: &'static str, mut done: impl FnMut(u64) -> bool) {
        let mut started = 0_u64;
        while !done(started) {
            let permit = Arc::clone(&self.sem).acquire_owned().await.unwrap();
            let grpc = connect(self.grpc_port).await;
            let wire = Arc::clone(&self.wire);
            let a = SINGLE_BASE + self.next;
            self.next += 1;
            assert!(self.next < SINGLE_SPAN);
            self.set.spawn(async move {
                let r = pair(grpc, wire, a).await;
                drop(permit);
                (label, r)
            });
            started += 1;
            tokio::time::sleep(self.interval).await;
        }
    }

    /// Waits for every pair in flight.
    async fn settle(&mut self) {
        while let Some(r) = self.set.join_next().await {
            let (label, r) = r.unwrap();
            for c in r {
                self.changes.push((label, c));
            }
        }
    }
}

fn quantile(xs: &mut [f64], q: f64) -> f64 {
    xs.sort_by(f64::total_cmp);
    if xs.is_empty() {
        return f64::NAN;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let i = ((xs.len() as f64 * q).ceil() as usize).clamp(1, xs.len()) - 1;
    xs[i]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Waits until `count` reaches `want`, reporting progress.
async fn until_count(wire: &Wire, count: &AtomicU64, want: u64, limit: Duration) {
    let deadline = Instant::now() + limit;
    while count.load(Ordering::Relaxed) < want {
        if let Some(why) = wire.ended.lock().unwrap().clone() {
            panic!("the session ended: {why}");
        }
        assert!(
            Instant::now() < deadline,
            "the peer has {} of {want}",
            count.load(Ordering::Relaxed)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn scrape(port: u16) -> std::io::Result<String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut text = String::new();
    stream.read_to_string(&mut text).await?;
    Ok(text)
}

// ── The measurement ─────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "a measurement: run by hand in a release build (see the module docs)"]
async fn urgent_changes_during_a_large_origination_load() {
    let routes = u32::try_from(env_or("IRONBGP_281_ROUTES", 2_900_000)).unwrap();
    let batch = u32::try_from(env_or("IRONBGP_281_BATCH", 100_000)).unwrap();
    let steady = env_or("IRONBGP_281_STEADY", 100);

    let prefixes = batch_prefixes(
        routes,
        env_or("IRONBGP_281_MIXED", 0) == 1,
        env_or("IRONBGP_281_RANDOM", 0) == 1,
    );
    let originate: Vec<Vec<u8>> = prefixes
        .chunks(batch as usize)
        .map(|some| {
            Batch {
                routes: some.iter().cloned().map(entry_for).collect(),
            }
            .encode_to_vec()
        })
        .collect();
    let withdraw: Vec<Vec<u8>> = prefixes
        .chunks(batch as usize)
        .map(|some| {
            Prefixes {
                prefixes: some.to_vec(),
            }
            .encode_to_vec()
        })
        .collect();
    drop(prefixes);
    let largest = originate.iter().map(Vec::len).max().unwrap();
    assert!(largest <= 4 * 1024 * 1024, "a batch of {largest} bytes");

    let (site, daemon, wire) = daemon_and_peer().await;
    let mut d = Driver {
        grpc_port: daemon.grpc_port,
        wire: Arc::clone(&wire),
        next: 0,
        interval: Duration::from_millis(env_or("IRONBGP_281_INTERVAL_MS", 20)),
        sem: Arc::new(tokio::sync::Semaphore::new(
            usize::try_from(env_or("IRONBGP_281_CONCURRENCY", 256)).unwrap(),
        )),
        set: tokio::task::JoinSet::new(),
        changes: Vec::new(),
    };

    // `IRONBGP_281_TRACE=1`: the daemon's own view of its outbound backlog, once a
    // second, for diagnosis only (no verdict uses it).
    if env_or("IRONBGP_281_TRACE", 0) == 1 {
        let port = daemon.metrics_port;
        tokio::spawn(async move {
            let t0 = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Ok(text) = scrape(port).await else {
                    continue;
                };
                let pick: Vec<&str> = text
                    .lines()
                    .filter(|l| {
                        (l.starts_with("ironbgpd_bgp_outbound_pending_prefixes")
                            || l.starts_with("ironbgpd_bgp_outbound_oldest_pending_seconds"))
                            && l.contains("ipv4")
                    })
                    .map(|l| l.rsplit(' ').next().unwrap_or(""))
                    .collect();
                eprintln!(
                    "trace {:.1} s: pending, oldest_s = {pick:?}",
                    t0.elapsed().as_secs_f64()
                );
            }
        });
    }

    // Steady, empty table.
    d.run_until("steady-empty", |n| n >= steady).await;
    d.settle().await;

    // The load: the batches one after another, as a controller sends them,
    // with single changes throughout and until the peer has every route.
    for (name, bodies, method, count, label_calls, label_drain) in [
        (
            "originate",
            &originate,
            ORIGINATE_ROUTES,
            &wire.batch_announced,
            "load-calls",
            "load-drain",
        ),
        (
            "withdraw",
            &withdraw,
            WITHDRAW_ROUTES,
            &wire.batch_withdrawn,
            "unload-calls",
            "unload-drain",
        ),
    ] {
        let calls_done = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let loader = tokio::spawn({
            let bodies = bodies.clone();
            let calls_done = Arc::clone(&calls_done);
            let port = daemon.grpc_port;
            async move {
                let mut grpc = connect(port).await;
                let mut took = Vec::new();
                for body in bodies {
                    let s = Instant::now();
                    let answer = unary(&mut grpc, method, body).await;
                    took.push(s.elapsed());
                    assert!(Count::decode(&answer[..]).unwrap().count > 0);
                }
                calls_done.store(true, Ordering::SeqCst);
                (took, t0.elapsed())
            }
        });
        d.run_until(label_calls, |_| calls_done.load(Ordering::SeqCst))
            .await;
        let want = u64::from(routes);
        d.run_until(label_drain, |_| count.load(Ordering::Relaxed) >= want)
            .await;
        until_count(&wire, count, want, Duration::from_secs(300)).await;
        let t_wire = t0.elapsed();
        let (took, t_calls) = loader.await.unwrap();
        let longest = took.iter().max().copied().unwrap_or_default();
        eprintln!(
            "{name}: {routes} routes in {} calls of {batch}: calls done after {:.2} s (longest \
             call {:.0} ms), every route at the peer after {:.2} s",
            took.len(),
            t_calls.as_secs_f64(),
            ms(longest),
            t_wire.as_secs_f64()
        );
        let status = std::fs::read_to_string(format!("/proc/{}/status", daemon.child.id()));
        if let Some(peak) = status.ok().and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmHWM:").map(|v| v.trim().to_owned()))
        }) {
            eprintln!("{name}: the daemon's peak memory so far: {peak}");
        }
        let after = if name == "originate" {
            "steady-full"
        } else {
            "steady-empty-again"
        };
        d.settle().await;
        d.run_until(after, |n| n >= steady).await;
        d.settle().await;
    }
    assert!(wire.ended.lock().unwrap().is_none(), "the session ended");

    // Report.
    eprintln!(
        "{:<20} {:>7} {:>5} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "class", "op", "n", "wire p50", "wire p99", "wire max", "api p99", "api max"
    );
    for label in [
        "steady-empty",
        "load-calls",
        "load-drain",
        "steady-full",
        "unload-calls",
        "unload-drain",
        "steady-empty-again",
    ] {
        for op in [Op::Block, Op::Unblock] {
            let sel: Vec<&Change> = d
                .changes
                .iter()
                .filter(|(l, c)| *l == label && c.op == op)
                .map(|(_, c)| c)
                .collect();
            let mut w: Vec<f64> = sel.iter().map(|c| ms(c.wire)).collect();
            let mut a: Vec<f64> = sel.iter().map(|c| ms(c.api)).collect();
            eprintln!(
                "{label:<20} {:>7} {:>5} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1}",
                format!("{op:?}"),
                sel.len(),
                quantile(&mut w, 0.5),
                quantile(&mut w, 0.99),
                quantile(&mut w, 1.0),
                quantile(&mut a, 0.99),
                quantile(&mut a, 1.0),
            );
        }
    }
    if let Ok(path) = std::env::var("IRONBGP_281_OUT") {
        use std::fmt::Write as _;
        let t0 = d.changes.iter().map(|(_, c)| c.start).min().unwrap();
        let mut out = String::from("class\top\tprefix\tstart_s\tapi_ms\twire_ms\n");
        for (l, c) in &d.changes {
            let _ = writeln!(
                out,
                "{l}\t{:?}\t{}\t{:.6}\t{:.3}\t{:.3}",
                c.op,
                slash32(c.prefix),
                (c.start - t0).as_secs_f64(),
                ms(c.api),
                ms(c.wire)
            );
        }
        std::fs::write(path, out).unwrap();
    }
    eprintln!("UPDATEs read: {}", wire.updates.load(Ordering::Relaxed));
    let store = site.originated_store();
    eprintln!(
        "store: {} ({:?} bytes)",
        store.display(),
        std::fs::metadata(&store).map(|m| m.len()).ok()
    );
    if let Ok(text) = scrape(daemon.metrics_port).await {
        for l in text.lines().filter(|l| {
            !l.starts_with('#')
                && (l.contains("originated_store")
                    || l.contains("single_change_waited")
                    || l.contains("state_lock_hold_seconds_count")
                    || l.contains("state_lock_hold_seconds_sum"))
        }) {
            eprintln!("metric {l}");
        }
    }
}
