//! Issue #312: a BGP listener that cannot be bound again after a TCP MD5 key
//! change is reported down until it is, and nothing else is.
//!
//! The bind failure is the kernel's own `EADDRINUSE`, from [`Blocker`]. The
//! key port is a fake: whether the kernel enforces a key does not matter here.
//! Linux only, because [`Blocker`] is, and because elsewhere no key is ever
//! installed (`KernelTcpMd5`), so a listener never replaces its socket.
//!
//! The clock is paused while nothing depends on the network, so that half a
//! minute of retries takes no time. Everything runs on the test's one thread,
//! which is where the mutants, the metrics recorder and the log capture are.

use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use ironbgp_session::transport::listener::{BgpListener, ListenerKeys};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use socket2::{Domain, Socket, Type};
use tokio::sync::mpsc;

use super::{
    listener_md5_tests::{FakePort, Incoming, key, session_got_connection},
    mutants::{Mutant, activate},
    supervision_tests::{FRESH_PROCESS, in_fresh_process},
    *,
};
use crate::log_capture::{Captured, capture};
use crate::supervision::{
    health::{Health, ListenerFamily, Report, Status},
    log_limit::LogLimit,
};

/// Makes the kernel refuse to bind an address again once its listener has
/// closed. It is a socket bound there beside the listener, which Linux allows
/// while both have `SO_REUSEADDR` and this one does not listen
/// (`inet_csk_bind_conflict`). Without the option it conflicts with any later
/// bind. Dropping it frees the address.
pub(super) struct Blocker(Socket);

impl Blocker {
    /// Must come before the listener: nothing binds beside one that listens.
    pub(super) fn beside(addr: SocketAddr) -> io::Result<Self> {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
        if addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.set_reuse_address(true)?;
        socket.bind(&addr.into())?;
        Ok(Self(socket))
    }

    pub(super) fn block(&self) {
        self.0.set_reuse_address(false).unwrap();
    }

    /// Lets the listener bind again, and still holds the port: the system
    /// gives it to nobody who asks for any port.
    pub(super) fn unblock(&self) {
        self.0.set_reuse_address(true).unwrap();
    }

    pub(super) fn addr(&self) -> SocketAddr {
        self.0.local_addr().unwrap().as_socket().unwrap()
    }
}

/// How long, on the test's clock, an observation is waited for.
const DEADLINE: Duration = Duration::from_secs(120);

async fn until(what: &str, holds: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !holds() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const BIND_FAILURES: &str = "ironbgpd_bgp_listener_bind_failures_total";
const ACCEPT_ERRORS: &str = "ironbgpd_bgp_accept_errors_total";
const DEGRADED: &str = "ironbgpd_health_degraded";

/// The series `name{label}`, whichever its label's name; 0 if there is none.
fn metric(metrics: &Snapshotter, name: &str, label: &str) -> u64 {
    metrics
        .snapshot()
        .into_vec()
        .into_iter()
        .find(|(k, ..)| k.key().name() == name && k.key().labels().any(|l| l.value() == label))
        .map_or(0, |(_, _, _, value)| match value {
            DebugValue::Counter(n) => n,
            DebugValue::Gauge(g) => u64::from(g.0 > 0.0),
            DebugValue::Histogram(_) => panic!("{name} is a histogram"),
        })
}

/// One family's listener, its peer (the loopback address) and that peer's
/// session.
struct Side {
    family: ListenerFamily,
    blocker: Option<Blocker>,
    addr: SocketAddr,
    session: mpsc::Receiver<SessionCommand>,
}

struct Rig {
    keys: Md5Keys<FakePort>,
    health: Health,
    sides: Vec<Side>,
}

/// A listener beside the blocker that `choose` returns. The system gives a
/// blocker's port to nobody, but a process that had chosen it before can still
/// listen there first, since the blocker allows one listener: then another is
/// chosen (#253).
fn blocked(
    mut choose: impl FnMut() -> Blocker,
    keys: &Md5Keys<FakePort>,
) -> (Blocker, BgpListener<FakePort>) {
    for _ in 0..8 {
        let blocker = choose();
        match super::peer::bind_bgp_listener(blocker.addr(), Arc::clone(keys)) {
            Ok(listener) => return (blocker, listener),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
            Err(e) => panic!("{}: {e}", blocker.addr()),
        }
    }
    panic!("8 ports were each taken by another process");
}

#[tokio::test]
async fn a_port_another_process_listens_on_first_is_replaced() {
    let any = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let mut other = None;
    let mut taken = None;
    let choose = || {
        let blocker = Blocker::beside(any).unwrap();
        if taken.is_none() {
            taken = Some(blocker.addr());
            // As the other process does: std sets `SO_REUSEADDR`.
            other = Some(std::net::TcpListener::bind(blocker.addr()).unwrap());
        }
        blocker
    };
    let (blocker, listener) = blocked(choose, &keys);
    assert_eq!(listener.local_addr(), blocker.addr());
    assert_ne!(Some(blocker.addr()), taken);
    drop(other);
}

/// Serves a listener on each loopback address, as `start_bgp_listeners` does
/// on the unspecified ones.
async fn rig() -> Rig {
    let keys: Md5Keys<FakePort> = Arc::new(ListenerKeys::new(FakePort::new(true)));
    let incoming: Incoming = Arc::default();
    let health = Health::new();
    let mut sides = Vec::new();
    for (family, ip) in [
        (ListenerFamily::Ipv4, IpAddr::from(Ipv4Addr::LOCALHOST)),
        (ListenerFamily::Ipv6, IpAddr::from(Ipv6Addr::LOCALHOST)),
    ] {
        let any = SocketAddr::new(ip, 0);
        let (blocker, listener) = blocked(|| Blocker::beside(any).unwrap(), &keys);
        let addr = blocker.addr();
        let (to_session, session) = mpsc::channel(4);
        incoming.write().await.insert(ip, to_session);
        health.listener_bound(family);
        tokio::spawn(super::peer::serve_bgp_listener(
            listener,
            Arc::clone(&incoming),
            health.clone(),
        ));
        sides.push(Side {
            family,
            blocker: Some(blocker),
            addr,
            session,
        });
    }
    health.startup_complete();
    Rig {
        keys,
        health,
        sides,
    }
}

impl Rig {
    /// The report, and the gauges published from it as the supervisor does.
    fn report(&self) -> Report {
        // The event loop is not part of the rig.
        self.health.heartbeat().beat();
        let report = self.health.report();
        crate::metrics::publish_health(&report);
        report
    }
}

impl Side {
    fn code(&self) -> &'static str {
        match self.family {
            ListenerFamily::Ipv4 => "bgp_listener_ipv4_down",
            ListenerFamily::Ipv6 => "bgp_listener_ipv6_down",
        }
    }

    /// Whether a connection reaches the session. On the real clock, since it
    /// crosses the network.
    async fn accepts(&mut self) -> bool {
        tokio::time::resume();
        let connected = std::net::TcpStream::connect(self.addr);
        let accepts = connected.is_ok() && session_got_connection(&mut self.session).await;
        tokio::time::pause();
        accepts
    }
}

const DOWN_LINE: &str = "BGP listener cannot be bound again after a TCP MD5 key change; \
                         dial-only for this address family until it is";

/// `family`'s listener fails to be bound again, keeps failing for half a
/// minute, and then succeeds. The other family's is left alone.
async fn outage(family: ListenerFamily) {
    let recorder = DebuggingRecorder::new();
    let metrics = recorder.snapshotter();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let (log, _log) = capture("info".into());
    let mut rig = rig().await;
    let down = rig.sides.iter().position(|s| s.family == family).unwrap();
    let up = 1 - down;
    let (code, other_code) = (rig.sides[down].code(), rig.sides[up].code());
    let failures = || metric(&metrics, BIND_FAILURES, family.afi());

    assert_eq!(rig.report().status, Status::Ok, "precondition");
    assert!(rig.sides[down].accepts().await, "precondition");

    // Failure.
    rig.sides[down].blocker.as_ref().unwrap().block();
    let peer = rig.sides[down].addr.ip();
    let began = tokio::time::Instant::now();
    set_listener_key(&rig.keys, peer, TcpMd5Auth::required(key("k"))).unwrap();
    until("a failed bind is counted", || failures() > 0).await;
    let refused = std::net::TcpStream::connect(rig.sides[down].addr).unwrap_err();
    assert_eq!(
        refused.kind(),
        io::ErrorKind::ConnectionRefused,
        "precondition: nothing listens"
    );
    let report = rig.report();
    assert_eq!(report.degraded_codes(), [code], "at the first failure");
    assert!(report.ready, "the other listener accepts: {report:?}");
    assert!(rig.sides[up].accepts().await, "the other family");

    // Continued failure.
    until("300 failed binds", || failures() >= 300).await;
    assert_eq!(rig.report().degraded_codes(), [code], "while it lasts");
    assert_eq!(metric(&metrics, DEGRADED, code), 1);
    assert_eq!(metric(&metrics, DEGRADED, other_code), 0);
    let lines = log.with_message(DOWN_LINE).len();
    let most = 1 + began.elapsed().as_secs() / LogLimit::INTERVAL.as_secs();
    assert!(
        (2..=usize::try_from(most).unwrap()).contains(&lines),
        "{lines} lines for {} failures, at most {most} expected",
        failures()
    );

    // Recovery, though nobody connects.
    drop(rig.sides[down].blocker.take());
    until("the recovery reaches health", || {
        rig.report().status == Status::Ok
    })
    .await;
    assert_eq!(metric(&metrics, DEGRADED, code), 0);
    let recovered = log.one("BGP listener bound again");
    assert_eq!(recovered.field("failures"), Some(&*failures().to_string()));
    assert!(rig.sides[down].accepts().await, "after the recovery");

    let other = rig.sides[up].family.afi();
    assert_eq!(metric(&metrics, BIND_FAILURES, other), 0);
    for afi in ["ipv4", "ipv6"] {
        assert_eq!(metric(&metrics, ACCEPT_ERRORS, afi), 0, "{afi}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_ipv4_listener_not_bound_again_is_reported_until_it_is() {
    outage(ListenerFamily::Ipv4).await;
}

#[tokio::test(start_paused = true)]
async fn an_ipv6_listener_not_bound_again_is_reported_until_it_is() {
    outage(ListenerFamily::Ipv6).await;
}

/// Control: the daemon before #312.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "at the first failure")]
async fn the_outage_check_fails_when_it_is_not_reported() {
    let _on = activate(Mutant::ListenerOutageUnreported);
    outage(ListenerFamily::Ipv4).await;
}

/// Control: the two listeners are told apart.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "never: a failed bind is counted")]
async fn the_outage_check_fails_when_the_family_is_wrong() {
    let _on = activate(Mutant::ListenerOutageWrongFamily);
    outage(ListenerFamily::Ipv6).await;
}

/// Control: the outage does not outlive its cause.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "never: the recovery reaches health")]
async fn the_outage_check_fails_when_the_recovery_is_not_reported() {
    let _on = activate(Mutant::ListenerRecoveryUnreported);
    outage(ListenerFamily::Ipv4).await;
}

/// Control: the bound on the log.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "300 lines for 300 failures")]
async fn the_outage_check_fails_when_every_failure_is_logged() {
    let _on = activate(Mutant::ListenerErrorsUnbounded);
    outage(ListenerFamily::Ipv4).await;
}

// ── an accept error that is not an outage ────────────────────────────────────

/// What a listener that cannot accept for want of descriptors did.
#[derive(Debug, PartialEq, Eq)]
struct Starved {
    /// While it lasted.
    degraded: Vec<&'static str>,
    bind_failures: u64,
    /// Whether the log stayed within a line per interval.
    log_bounded: bool,
    /// Whether the connection that could not be accepted then was, later.
    accepted_after: bool,
}

/// Holds this process at its descriptor limit until 300 accepts have failed
/// (`EMFILE`). In a process of its own only: every thread shares the limit.
async fn starved() -> Starved {
    use nix::sys::resource::{Resource::RLIMIT_NOFILE, getrlimit, setrlimit};

    let recorder = DebuggingRecorder::new();
    let metrics = recorder.snapshotter();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let (log, _log): (Captured, _) = capture("info".into());
    let mut rig = rig().await;
    let side = &mut rig.sides[0];
    let _client = std::net::TcpStream::connect(side.addr).unwrap();

    let (soft, hard) = getrlimit(RLIMIT_NOFILE).unwrap();
    setrlimit(RLIMIT_NOFILE, 0, hard).unwrap();
    let began = tokio::time::Instant::now();
    let errors = || metric(&metrics, ACCEPT_ERRORS, "ipv4");
    until("300 failed accepts", || errors() >= 300).await;
    let elapsed = began.elapsed();
    setrlimit(RLIMIT_NOFILE, soft, hard).unwrap();

    let lines = log.with_message("BGP listener accept error").len();
    let most = 1 + elapsed.as_secs() / LogLimit::INTERVAL.as_secs();
    let degraded = rig.report().degraded_codes();
    tokio::time::resume();
    Starved {
        degraded,
        bind_failures: metric(&metrics, BIND_FAILURES, "ipv4"),
        log_bounded: lines >= 1 && lines <= usize::try_from(most).unwrap(),
        accepted_after: session_got_connection(&mut rig.sides[0].session).await,
    }
}

/// The listener still listens at the process's descriptor limit, and accepts
/// what is queued when descriptors are free again: it is not down.
#[test]
fn a_listener_at_the_descriptor_limit_is_not_reported_down() {
    alone(
        "a_listener_at_the_descriptor_limit_is_not_reported_down",
        || {
            let expected = Starved {
                degraded: vec![],
                bind_failures: 0,
                log_bounded: true,
                accepted_after: true,
            };
            assert_eq!(run_starved(), expected);
        },
    );
}

/// Controls: the check above fails if any accept error is an outage, and if
/// each one is logged.
#[test]
fn the_descriptor_limit_check_fails_when_it_should() {
    alone("the_descriptor_limit_check_fails_when_it_should", || {
        {
            let _on = activate(Mutant::AcceptErrorReportedDown);
            assert_eq!(run_starved().degraded, ["bgp_listener_ipv4_down"]);
        }
        let _on = activate(Mutant::ListenerErrorsUnbounded);
        assert!(!run_starved().log_bounded);
    });
}

fn run_starved() -> Starved {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(starved())
}

/// Runs `body` in a process with no other test in it.
fn alone(test: &str, body: impl FnOnce()) {
    if std::env::var_os(FRESH_PROCESS).is_none() {
        in_fresh_process(&format!("daemon::listener_outage_tests::{test}"), None);
    } else {
        body();
    }
}
