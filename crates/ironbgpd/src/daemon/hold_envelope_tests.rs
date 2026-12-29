// daemon/hold_envelope_tests.rs — every hold of the state lock, by kind, while
// the real daemon originates a large table and sends it to several loopback
// receivers (#107, ADR-071).
//
// A measurement, not a check: its figures depend on the machine, so it is
// `#[ignore]`d. Run it in a release build, on a quiet host:
//
// ```text
// IRONBGP_ENVELOPE_N=3000000 IRONBGP_ENVELOPE_PEERS=8 \
//   cargo test --release -p ironbgpd hold_envelope -- --ignored --nocapture
// ```
//
// The daemon is the real one (`build_daemon`, the event loop, session tasks
// over loopback TCP). The receivers are eBGP peers at 127.0.0.2 onwards that
// read as fast as they can and count what they get; the oracle for "a dump is
// complete" is their count, not the daemon's. Management changes go through
// the same functions the gRPC handlers call, with the daemon's hold limits:
// batches through `grpc::batch::apply_in_holds`, single changes in one
// `grpc_originate` or `grpc_withdraw` hold. Every hold is recorded by
// `lock_timing::trace`, and each phase prints, per kind, the number of holds
// and their wall-clock p50, p99 and longest, and the longest CPU time.
//
// Phases:
//
// 1. `replay`   — N routes originated in batches of 10,000, no session up
//    (a management client's replay before sessions start; ADR-062).
// 2. `dump`     — every receiver connects and takes the whole table.
// 3. `changes`  — 200 single originations and withdrawals, 5 ms apart.
// 4. `flap`     — each receiver in turn drops its connection; the daemon
//    tears the session down, reconnects and sends the table again.
// 5. `grow`     — N/2 more routes originated in batches with every session
//    up: the tables grow under holds.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use ironbgp_rib::RouteBuilder;
use ironbgp_session::framing::BgpCodec;
use ironbgp_session::message::{BgpMessage, Capability, OpenMessage};
use ironbgp_session::transport::{self, SessionConfig, SpawnedSessionHandle};
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::codec::{FramedRead, FramedWrite};

use super::outbound_queue::HoldLimits;
use super::{Class, DaemonState, build_daemon};
use crate::config;
use crate::grpc::batch::{Holds, apply_in_holds};
use crate::lock_timing::trace::{self, Hold};
use crate::management::Lifecycle;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 255, 0, 1);
const BATCH: u32 = 10_000;
const TIMEOUT: Duration = Duration::from_secs(600);

fn env(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// The `i`th prefix: /32s from 10.0.0.0 up.
fn prefix(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
}

fn route(i: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(prefix(i), Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Local)
        .build()
}

fn peer_address(i: usize) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2 + u8::try_from(i).unwrap()))
}

/// What one receiver has counted on its current session.
#[derive(Default)]
struct Counts {
    announced: AtomicU64,
    withdrawn: AtomicU64,
    end_of_ribs: AtomicU64,
    /// Sessions completed so far.
    sessions: AtomicU64,
}

/// A receiver: accepts the daemon's dial, completes the handshake, and reads
/// and counts until told to drop the connection.
struct Receiver {
    counts: Arc<Counts>,
    tasks: Vec<JoinHandle<()>>,
}

impl Receiver {
    async fn accept(listener: &TcpListener, asn: u32, counts: Arc<Counts>) -> Self {
        let (stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
            .await
            .expect("the session never dialled")
            .unwrap();
        let (r, w) = stream.into_split();
        let mut reader = FramedRead::new(r, BgpCodec::new());
        let mut writer = FramedWrite::new(w, BgpCodec::new());
        let open = reader.next().await.unwrap().unwrap();
        assert!(matches!(open, BgpMessage::Open(_)), "{open:?}");
        writer
            .send(BgpMessage::Open(OpenMessage {
                version: 4,
                my_as: u16::try_from(asn).unwrap(),
                hold_time: 90,
                bgp_id: Ipv4Addr::new(10, 254, 0, 1),
                capabilities: vec![Capability::FourByteAsn(asn)],
            }))
            .await
            .unwrap();
        let ack = reader.next().await.unwrap().unwrap();
        assert!(matches!(ack, BgpMessage::Keepalive), "{ack:?}");
        writer.send(BgpMessage::Keepalive).await.unwrap();
        counts.announced.store(0, Ordering::SeqCst);
        counts.withdrawn.store(0, Ordering::SeqCst);
        counts.end_of_ribs.store(0, Ordering::SeqCst);
        counts.sessions.fetch_add(1, Ordering::SeqCst);
        let c = Arc::clone(&counts);
        let keepalives = tokio::spawn(async move {
            while writer.send(BgpMessage::Keepalive).await.is_ok() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        let reads = tokio::spawn(async move {
            while let Some(Ok(message)) = reader.next().await {
                if let BgpMessage::Update(u) = message {
                    if u.withdrawn.is_empty() && u.attributes.is_empty() && u.announced.is_empty() {
                        c.end_of_ribs.fetch_add(1, Ordering::SeqCst);
                    }
                    c.announced
                        .fetch_add(u.announced.len() as u64, Ordering::Relaxed);
                    c.withdrawn
                        .fetch_add(u.withdrawn.len() as u64, Ordering::Relaxed);
                }
            }
        });
        Self {
            counts,
            tasks: vec![keepalives, reads],
        }
    }

    /// Drops the connection, as a lost link would.
    fn drop_connection(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }

    async fn wait_for(&self, announced: u64) {
        let deadline = Instant::now() + TIMEOUT;
        while self.counts.end_of_ribs.load(Ordering::SeqCst) == 0
            || self.counts.announced.load(Ordering::SeqCst) < announced
        {
            assert!(Instant::now() < deadline, "the dump never completed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Per kind: holds, wall p50 / p99 / longest, CPU longest.
fn summary(phase: &str, holds: &[Hold]) -> String {
    let mut kinds: Vec<&str> = holds.iter().map(|h| h.kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let mut out = String::new();
    for kind in kinds {
        let mut wall: Vec<Duration> = holds
            .iter()
            .filter(|h| h.kind == kind)
            .map(|h| h.wall)
            .collect();
        wall.sort_unstable();
        let cpu = holds
            .iter()
            .filter(|h| h.kind == kind)
            .filter_map(|h| h.cpu)
            .max()
            .unwrap_or_default();
        let q = |p: f64| {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let i = ((wall.len() as f64 - 1.0) * p).round() as usize;
            wall[i].as_secs_f64() * 1e3
        };
        let past = wall
            .iter()
            .filter(|w| **w > Duration::from_micros(2_050))
            .count();
        let _ = writeln!(
            out,
            "ENVELOPE {phase:<8} {kind:<22} n={:<7} p50={:>8.3} p99={:>8.3} max={:>9.3} cpu_max={:>9.3} ms  past2.05ms={past}",
            wall.len(),
            q(0.5),
            q(0.99),
            wall.last().unwrap().as_secs_f64() * 1e3,
            cpu.as_secs_f64() * 1e3,
        );
    }
    out
}

/// `CLOCK_MONOTONIC` in nanoseconds, the clock `perf record -k
/// CLOCK_MONOTONIC` stamps samples with.
fn monotonic_ns() -> u128 {
    let ts = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).unwrap();
    u128::try_from(ts.tv_sec()).unwrap() * 1_000_000_000 + u128::try_from(ts.tv_nsec()).unwrap()
}

/// One line per hold longer than `IRONBGP_ENVELOPE_LONG_MS` (default 10 ms), with
/// its start and end on `CLOCK_MONOTONIC`, so a profile taken with `perf
/// record -k CLOCK_MONOTONIC` can be cut to the hold.
fn long_holds(phase: &str, holds: &[Hold], base: (Instant, u128)) -> String {
    let limit = Duration::from_millis(env("IRONBGP_ENVELOPE_LONG_MS", 10).into());
    let mut out = String::new();
    for h in holds.iter().filter(|h| h.wall > limit) {
        let start = base.1 + h.acquired.saturating_duration_since(base.0).as_nanos();
        let _ = writeln!(
            out,
            "LONGHOLD {phase} {} wall={:.3}ms cpu={:?} blocked={:?} usage={:?} mono_start_ns={start} mono_end_ns={}",
            h.kind,
            h.wall.as_secs_f64() * 1e3,
            h.cpu,
            h.blocked,
            h.usage,
            start + h.wall.as_nanos(),
        );
    }
    out
}

/// The holds released since `from` (an index into the trace).
fn since(tracing: &trace::Tracing, from: &mut usize) -> Vec<Hold> {
    let all = tracing.holds();
    let new = all[*from..].to_vec();
    *from = all.len();
    new
}

async fn originate_batches(state: &RwLock<DaemonState>, from: u32, to: u32) {
    let holds = Holds::daemon(Lifecycle::default());
    let mut i = from;
    while i < to {
        let end = (i + BATCH).min(to);
        let mut routes = (i..end).map(route);
        let total = (end - i) as usize;
        apply_in_holds(
            state,
            "grpc_originate_batch",
            &holds,
            total,
            Class::Ordinary,
            |s, n, changed| {
                let run = routes.by_ref().take(n).collect();
                changed
                    .v4
                    .extend(s.originate_routes_unsent(Class::Ordinary, run));
            },
        )
        .await
        .unwrap();
        i = end;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, not a check; see the file comment"]
async fn hold_envelope() {
    let n = env("IRONBGP_ENVELOPE_N", 3_000_000);
    let peers = env("IRONBGP_ENVELOPE_PEERS", 1) as usize;

    let mut text =
        format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\nbgp_port = 0\n");
    let mut listeners = Vec::new();
    for i in 0..peers {
        let address = peer_address(i);
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind((address, 0).into()).unwrap();
        let listener = socket.listen(4).unwrap();
        let port = listener.local_addr().unwrap().port();
        write!(
            text,
            "[[peers]]\naddress = \"{address}\"\nport = {port}\nremote_as = {}\n\
             import_default = \"accept\"\nexport_default = \"accept\"\n",
            65100 + i
        )
        .unwrap();
        listeners.push(listener);
    }
    let cfg: config::Config = toml::from_str(&text).unwrap();
    let spawn = |mut session: SessionConfig| -> SpawnedSessionHandle {
        session.connect_retry_time = transport::MIN_CONNECT_RETRY_TIME;
        transport::spawn(session)
    };
    let (state, event_rx, _event_tx, stop_senders, _incoming, _md5) =
        build_daemon(&cfg, spawn).await;
    state.write().await.hold_limits = HoldLimits::DAEMON;
    tokio::spawn(super::event_loop::run_event_loop(
        event_rx,
        Arc::clone(&state),
        Arc::clone(&stop_senders),
        None,
    ));
    let tracing = trace::start(&state);
    let base = (Instant::now(), monotonic_ns());
    let mut mark = 0;
    let mut report = String::new();

    // 1. replay
    let started = Instant::now();
    originate_batches(&state, 0, n).await;
    let _ = writeln!(
        report,
        "PHASE replay {:.2} s",
        started.elapsed().as_secs_f64()
    );
    let holds = since(&tracing, &mut mark);
    report.push_str(&summary("replay", &holds));
    report.push_str(&long_holds("replay", &holds, base));

    // 2. dump
    let started = Instant::now();
    let mut receivers = Vec::new();
    for (i, listener) in listeners.iter().enumerate() {
        receivers.push(
            Receiver::accept(listener, 65100 + u32::try_from(i).unwrap(), Arc::default()).await,
        );
    }
    for r in &receivers {
        r.wait_for(u64::from(n)).await;
    }
    let _ = writeln!(
        report,
        "PHASE dump {:.2} s",
        started.elapsed().as_secs_f64()
    );
    let holds = since(&tracing, &mut mark);
    report.push_str(&summary("dump", &holds));
    report.push_str(&long_holds("dump", &holds, base));

    // 3. changes
    for k in 0..100 {
        let extra = n + 10_000_000 + k;
        {
            let mut s = crate::lock_timing::write_timed(&state, "grpc_originate").await;
            s.originate_route(route(extra));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        {
            let mut s = crate::lock_timing::write_timed(&state, "grpc_withdraw").await;
            s.withdraw_originated_route(prefix(extra));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let holds = since(&tracing, &mut mark);
    report.push_str(&summary("changes", &holds));
    report.push_str(&long_holds("changes", &holds, base));

    // 4. flap
    let started = Instant::now();
    for i in 0..peers {
        receivers[i].drop_connection();
        let counts = Arc::clone(&receivers[i].counts);
        receivers[i] =
            Receiver::accept(&listeners[i], 65100 + u32::try_from(i).unwrap(), counts).await;
        receivers[i].wait_for(u64::from(n)).await;
    }
    let _ = writeln!(
        report,
        "PHASE flap {:.2} s",
        started.elapsed().as_secs_f64()
    );
    let holds = since(&tracing, &mut mark);
    report.push_str(&summary("flap", &holds));
    report.push_str(&long_holds("flap", &holds, base));

    // 5. grow
    let started = Instant::now();
    let more = n / 2;
    originate_batches(&state, n, n + more).await;
    for r in &receivers {
        r.wait_for(u64::from(n + more)).await;
    }
    let _ = writeln!(
        report,
        "PHASE grow {:.2} s",
        started.elapsed().as_secs_f64()
    );
    let holds = since(&tracing, &mut mark);
    report.push_str(&summary("grow", &holds));
    report.push_str(&long_holds("grow", &holds, base));

    println!("ENVELOPE n={n} peers={peers}\n{report}");
    for mut r in receivers {
        r.drop_connection();
    }
}
