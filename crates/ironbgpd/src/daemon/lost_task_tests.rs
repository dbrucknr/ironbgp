//! Issue #343, ADR-120: what a daemon that lost a required task still does, and
//! that nothing it does can keep it from exiting with that failure.
//!
//! What a process leaves behind is judged from outside it. Each wire test runs
//! itself again as a child process, in which the real supervisor watches a
//! daemon with real sessions, dialling a peer that the parent plays. The child
//! ends one of its own tasks and exits through the function `main` ends with.
//!
//! What a peer must see follows from the RFCs, not from `shutdown::policy`. A
//! daemon that fails is one that restarts, so a Graceful Restart peer must be
//! left retaining our routes, as when the connection just dies (RFC 4724
//! §4.2). With "N" exchanged any NOTIFICATION but a Hard Reset does that
//! (RFC 8538 §4); without it none may be sent (RFC 4724 §4: "the normal BGP
//! procedures MUST be followed when the TCP session terminates due to the
//! sending or receiving of a BGP NOTIFICATION message"). A peer without
//! Graceful Restart removes the routes either way (RFC 4271 §8.2.2).

use std::{
    io::{Read as _, Write as _},
    net::TcpStream,
    time::Instant,
};

use ironbgp_session::{
    message::{BgpMessage, GracefulRestartFamily, OpenMessage},
    transport,
};
use ironbgp_types::AfiSafi;

use super::{super::mutants, *};
use crate::panic_hook::tests::{Ended, child, run, scenario};

// ── The peer, played by the parent ───────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerKind {
    GracefulRestartWithN,
    GracefulRestartWithoutN,
    NoGracefulRestart,
}

/// What a session's peer read after it was Established.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Seen {
    /// Each NOTIFICATION, from its code on: code, subcode, data.
    notifications: Vec<Vec<u8>>,
}

/// Longer than any child takes.
const PEER_HANGS: Duration = Duration::from_secs(60);

/// One message: its type and its body. `None` when the connection has ended,
/// cleanly or not: a process that exits may have it reset.
fn read_message(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut header = [0; 19];
    stream.read_exact(&mut header).ok()?;
    let length = usize::from(u16::from_be_bytes([header[16], header[17]]));
    let mut body = vec![0; length - 19];
    stream.read_exact(&mut body).ok()?;
    Some((header[18], body))
}

/// Establishes, announces a route and reads until the connection ends. `None`
/// if it ended first. The connection comes back too, its side still open.
fn play(mut stream: TcpStream, kind: PeerKind) -> (Option<Seen>, TcpStream) {
    const OPEN: u8 = 1;
    const NOTIFICATION: u8 = 3;
    const KEEPALIVE: u8 = 4;
    stream.set_read_timeout(Some(PEER_HANGS)).unwrap();
    let mut capabilities = vec![
        Capability::FourByteAsn(65002),
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
    ];
    if kind != PeerKind::NoGracefulRestart {
        capabilities.push(Capability::GracefulRestart {
            // RFC 8538 §2: the Restart Flags' "N" bit.
            restart_flags: if kind == PeerKind::GracefulRestartWithN {
                0b0100
            } else {
                0
            },
            restart_time: 120,
            families: vec![GracefulRestartFamily {
                afi_safi: AfiSafi::IPV4_UNICAST,
                forwarding_preserved: true,
            }],
        });
    }
    let open = BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities,
    });
    let SessionEvent::RouteUpdate(route) = announce() else {
        unreachable!()
    };
    let mut seen = None;
    while let Some((kind, body)) = read_message(&mut stream) {
        let answer = match kind {
            OPEN => open.encode(),
            KEEPALIVE if seen.is_none() => {
                seen = Some(Seen::default());
                [
                    BgpMessage::Keepalive.encode(),
                    BgpMessage::Update(route.clone()).encode(),
                ]
                .concat()
            }
            KEEPALIVE => BgpMessage::Keepalive.encode(),
            NOTIFICATION => {
                if let Some(seen) = &mut seen {
                    seen.notifications.push(body);
                }
                continue;
            }
            _ => continue,
        };
        // A failed write shows as the end of the connection on the next read.
        let _ = stream.write_all(&answer);
    }
    (seen, stream)
}

/// Runs `test` in a child process that carries out `scenario`, with a peer of
/// `kind`, and returns how the child ended and what the peer read. A child that
/// found a port taken dials again from its next start; the last session counts.
///
/// `ends_its_side`: whether the peer closes its connection once it has read the
/// daemon's close, as a speaker does.
fn lose(test: &str, scenario: &str, kind: PeerKind, ends_its_side: bool) -> (Ended, Seen) {
    lose_with(test, scenario, kind, ends_its_side, &[])
}

/// [`lose`], with `env` set to 1 in the child.
fn lose_with(
    test: &str,
    scenario: &str,
    kind: PeerKind,
    ends_its_side: bool,
    env: &[&str],
) -> (Ended, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Each connection has a thread, as a router serves all of its sessions. A
    // daemon given up on for a port is aborted, not stopped, and its session
    // lives on in the child; played one at a time, the next was never answered.
    let playing = std::thread::spawn(move || {
        let mut players = vec![];
        loop {
            let (stream, _) = listener.accept().unwrap();
            // The parent's word that the child has ended.
            let mut first = [0];
            if stream.peek(&mut first).is_ok_and(|n| n == 1) && first == [0] {
                break;
            }
            players.push(std::thread::spawn(move || {
                let (seen, stream) = play(stream, kind);
                (seen, (!ends_its_side).then_some(stream))
            }));
        }
        let played = players.into_iter().map(|p| p.join().unwrap());
        played.filter_map(|(seen, _)| seen).last()
    });
    let mut command = child(
        &format!("daemon::supervision_tests::lost_task::{test}"),
        scenario,
    );
    command
        .env("RUST_LOG", "info")
        .env(PEER_PORT, port.to_string())
        .envs(env.iter().map(|name| (name, "1")));
    let ended = run(command);
    TcpStream::connect(("127.0.0.1", port))
        .unwrap()
        .write_all(&[0])
        .unwrap();
    let seen = playing.join().unwrap();
    let seen = seen.unwrap_or_else(|| panic!("no session:\n{}{}", ended.stdout, ended.stderr));
    (ended, seen)
}

// ── The daemon, run by the child ─────────────────────────────────────────

const PEER_PORT: &str = "IRONBGPD_TEST_PEER_PORT";
/// Set in a child whose first start finds a port taken.
const PORT_TAKEN: &str = "IRONBGPD_TEST_PORT_TAKEN";
/// What the child says on standard error; its log is on standard output.
const ROUTES_LEFT: &str = "kernel routes left: ";

/// Everything that can be required is, and a stop may take five minutes: far
/// more than the sequence after a loss may, so that a test sees which bound
/// applied.
fn everything_required(p: &Ports, mode: &str) -> String {
    format!(
        "shutdown_deadline = 300\nshutdown_mode = \"{mode}\"\nshutdown_message = \"upgrade\"\n\
         graceful_restart_time = 120\nhealth_port = {}\nfib_required = true\n{}",
        p.health,
        rpki(p.rtr, true)
    )
}

/// The child: a daemon with a real session to the parent's peer, whose route
/// is in the kernel. `lose_a_task` ends one of its tasks. Then this process
/// exits as `main` does.
fn run_child(mode: &str, lose_a_task: impl AsyncFnOnce(&Daemon)) -> ! {
    let _flush = crate::start_log();
    let port: u16 = std::env::var(PEER_PORT).unwrap().parse().unwrap();
    // One thread, on which the mutants are active.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let exit = runtime.block_on(async {
        let (_held, first) = taken_ports();
        let (daemon, _) = start_free_by(
            first,
            |p| everything_required(p, mode),
            |mut cfg| {
                cfg.peers[0].address = "127.0.0.1".parse().unwrap();
                cfg.peers[0].port = port;
                start_real(cfg)
            },
        )
        .await;
        daemon.route_in_the_kernel().await;
        let kernel = daemon.kernel.clone();
        lose_a_task(&daemon).await;
        let exit = daemon.run.await.expect("run_until panicked");
        eprintln!("{ROUTES_LEFT}{}", kernel.routes().len());
        exit
    });
    crate::log_output::exit(crate::exit_status(exit));
}

/// In a child whose first start is to fail: ports for it, and what holds one of
/// them. Its IPv6 listener and its session come up all the same.
fn taken_ports() -> (Option<TcpListener>, Vec<Ports>) {
    if std::env::var_os(PORT_TAKEN).is_none() {
        return (None, vec![]);
    }
    let ports = ports();
    let held = TcpListener::bind(("0.0.0.0", ports.bgp)).unwrap();
    (Some(held), vec![ports])
}

/// [`start_with`], with the daemon's own sessions in place of mock ones.
fn start_real(cfg: config::Config) -> Daemon {
    let kernel = Kernel::healthy();
    let health = Health::new();
    let stopped = StopRequests::none();
    let stop = stopped.sender();
    let management =
        ManagementListener::load(&cfg.daemon.management, cfg.daemon.grpc_port, Path::new("."))
            .unwrap();
    let run = tokio::spawn(run_until(
        cfg,
        management,
        transport::spawn,
        health.clone(),
        std::future::ready(kernel.clone().parts()),
        stopped,
    ));
    Daemon {
        health,
        run,
        sessions: Arc::default(),
        starts: Arc::default(),
        told: Arc::default(),
        stop,
        kernel,
    }
}

impl Daemon {
    async fn route_in_the_kernel(&self) {
        let wait = async {
            while self.kernel.routes().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(HANG_GUARD, wait)
            .await
            .expect("the peer's route never reached the kernel");
    }

    /// Ends `task`. A BGP listener is required only as the last one.
    async fn lose(&self, task: Task) {
        if task == V4 {
            self.health.abort(V6);
            self.wait_for("degraded", |r| degraded(r, "bgp_listener_ipv6_down"))
                .await;
        }
        self.health.abort(task);
    }
}

fn task_named(label: &str) -> Task {
    Task::ALL.into_iter().find(|t| t.label() == label).unwrap()
}

/// Exit status 1, and the failure as the last line of the log.
fn assert_ended_by(ended: &Ended, task: &str) {
    let text = format!("{}{}", ended.stdout, ended.stderr);
    assert_eq!(ended.status.code(), Some(1), "{text}");
    let last = ended.stdout.lines().last().unwrap_or_default();
    assert!(
        last.contains("ERROR")
            && last.contains("ironbgpd exiting")
            && last.contains(&format!("required task {task} lost")),
        "the last line is not the failure: {last}\n{text}"
    );
}

const NOT_CLOSING: &str = "exiting without closing the BGP sessions";
/// RFC 4271 §4.5: code 6 (Cease, §6.7), subcode 0 (Unspecific), and no data: not
/// the operator's message for a stop.
const CEASE_UNSPECIFIC: [u8; 2] = [6, 0];

// ── Each task ────────────────────────────────────────────────────────────

/// Every task whose loss is fatal, with whether the sessions are then closed:
/// written out from ADR-120. The peer has "N", the one kind that tells the two
/// apart whatever the mode. `withdraw` is the default mode, and the one in which
/// a stop would send a Hard Reset and remove the kernel route.
#[test]
fn each_lost_task_closes_the_sessions_or_exits_at_once() {
    const TEST: &str = "each_lost_task_closes_the_sessions_or_exits_at_once";
    if let Some(task) = scenario() {
        run_child("withdraw", async |daemon| {
            daemon.lose(task_named(&task)).await;
        });
    }
    let tasks = [
        ("event_loop", false),
        ("command_processor", false),
        ("management_api", true),
        ("management_handler", false),
        ("fib_writer", false),
        ("health_listener", true),
        ("bgp_listener_ipv4", true),
        ("rpki_client", true),
        ("rpki_reevaluation", false),
        ("kernel_fib_tracking", true),
    ];
    // The other four never end the process: one listener is enough.
    assert_eq!(tasks.len() + 4, Task::ALL.len());
    for (task, closes) in tasks {
        let (ended, seen) = lose(TEST, task, PeerKind::GracefulRestartWithN, true);
        assert_ended_by(&ended, task);
        let expected: Vec<Vec<u8>> = if closes {
            vec![CEASE_UNSPECIFIC.to_vec()]
        } else {
            vec![]
        };
        assert_eq!(seen.notifications, expected, "{task}: {}", ended.stdout);
        assert_eq!(!ended.stdout.contains(NOT_CLOSING), closes, "{task}");
        assert_eq!(
            ended.stdout.contains("BGP sessions closed"),
            closes,
            "{task}: {}",
            ended.stdout
        );
        assert!(
            ended.stderr.contains(&format!("{ROUTES_LEFT}1")),
            "{task}: {}",
            ended.stderr
        );
    }
}

/// Neither mode has a Graceful Restart peer drop our routes, and either leaves
/// the kernel's.
#[test]
fn a_graceful_restart_peer_is_left_retaining_in_either_mode() {
    const TEST: &str = "a_graceful_restart_peer_is_left_retaining_in_either_mode";
    if let Some(mode) = scenario() {
        run_child(&mode, async |daemon| {
            daemon.lose(Task::HealthListener).await;
        });
    }
    let cease = vec![CEASE_UNSPECIFIC.to_vec()];
    for mode in ["withdraw", "retain"] {
        for (kind, expected) in [
            (PeerKind::GracefulRestartWithN, cease.clone()),
            (PeerKind::GracefulRestartWithoutN, vec![]),
            (PeerKind::NoGracefulRestart, cease.clone()),
        ] {
            let (ended, seen) = lose(TEST, mode, kind, true);
            assert_ended_by(&ended, "health_listener");
            assert_eq!(seen.notifications, expected, "{mode} {kind:?}");
            assert!(ended.stdout.contains("BGP sessions closed"), "{kind:?}");
            assert!(ended.stderr.contains(&format!("{ROUTES_LEFT}1")), "{mode}");
        }
    }
}

/// Regression: with a port of the first start taken, about one run in a
/// hundred beside others, the child hung.
#[test]
fn a_port_taken_at_the_first_start_does_not_hang_the_next() {
    const TEST: &str = "a_port_taken_at_the_first_start_does_not_hang_the_next";
    if scenario().is_some() {
        run_child("withdraw", async |daemon| {
            daemon.lose(Task::HealthListener).await;
        });
    }
    let kind = PeerKind::GracefulRestartWithN;
    let (ended, seen) = lose_with(TEST, "taken", kind, true, &[PORT_TAKEN]);
    assert!(
        ended.stderr.contains("start 1: bgp_listener_ipv4_down"),
        "precondition: {}",
        ended.stderr
    );
    assert_ended_by(&ended, "health_listener");
    assert_eq!(seen.notifications, [CEASE_UNSPECIFIC]);
}

// ── What can go wrong while they are closed ──────────────────────────────

/// The time a child took, from its log: between the line that says a task was
/// lost and the last.
fn time_to_exit(ended: &Ended) -> Duration {
    let at = |line: &str| {
        let time = line.split_whitespace().next().unwrap();
        let clock = time.split_once('T').unwrap().1.trim_end_matches('Z');
        let seconds = clock
            .split(':')
            .map(|part| part.parse::<f64>().unwrap())
            .fold(0.0, |sum, part| sum * 60.0 + part);
        Duration::from_secs_f64(seconds)
    };
    let lost = ended
        .stdout
        .lines()
        .find(|line| line.contains("required task lost"))
        .unwrap_or_else(|| panic!("no loss:\n{}", ended.stdout));
    let day = Duration::from_secs(24 * 60 * 60);
    let last = at(ended.stdout.lines().last().unwrap());
    // Past midnight, the clock has started again.
    last.checked_sub(at(lost))
        .or_else(|| (last + day).checked_sub(at(lost)))
        .unwrap()
}

/// Far from both what is allowed (2 s, and 1 s more for a blocked thread) and
/// what a stop would have been given (300 s): neither a slow machine nor the
/// wrong bound can be taken for the other.
const FAR_BELOW_A_STOP: Duration = Duration::from_secs(45);

fn assert_in_time(ended: &Ended) {
    let took = time_to_exit(ended);
    assert!(took < FAR_BELOW_A_STOP, "{took:?}: {}", ended.stdout);
}

/// A peer that does not end its side is waited for until the deadline of this
/// sequence, not that of a stop.
#[test]
fn a_peer_that_never_ends_its_side_does_not_delay_the_exit_past_the_short_deadline() {
    const TEST: &str =
        "a_peer_that_never_ends_its_side_does_not_delay_the_exit_past_the_short_deadline";
    if scenario().is_some() {
        run_child("withdraw", async |daemon| {
            daemon.lose(Task::HealthListener).await;
        });
    }
    let (ended, seen) = lose(TEST, "open", PeerKind::GracefulRestartWithN, false);
    assert_ended_by(&ended, "health_listener");
    assert_eq!(seen.notifications, [CEASE_UNSPECIFIC]);
    assert!(ended.stdout.contains("unconfirmed: 1"), "{}", ended.stdout);
    assert_in_time(&ended);
}

/// Whoever holds the state lock, the event loop waits for it and does not give
/// up its events. The sequence runs out of time and the process exits. The peer
/// sees what it sees without the sequence: the end of the connection.
#[test]
fn a_held_state_lock_does_not_keep_the_daemon_from_exiting() {
    const TEST: &str = "a_held_state_lock_does_not_keep_the_daemon_from_exiting";
    if scenario().is_some() {
        run_child("withdraw", async |daemon| {
            // Never released: the process ends with it held.
            std::mem::forget(daemon.health.state().write_owned().await);
            // It beats every second, unless it waits for the lock.
            let stuck = async {
                while daemon.health.heartbeat().age() < Some(Duration::from_secs(3)) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(HANG_GUARD, stuck).await.unwrap();
            daemon.lose(Task::HealthListener).await;
        });
    }
    let (ended, seen) = lose(TEST, "locked", PeerKind::GracefulRestartWithN, true);
    assert_ended_by(&ended, "health_listener");
    assert!(
        ended.stdout.contains("BGP sessions not all closed")
            && ended.stdout.contains("sessions=None"),
        "{}",
        ended.stdout
    );
    assert_eq!(seen, Seen::default());
    assert_in_time(&ended);
}

/// A panic in the sequence itself: without `catch_unwind` it would unwind `main`,
/// whose status is 101, and the failure would never be logged.
#[test]
fn a_panic_while_closing_still_exits_with_the_failure() {
    const TEST: &str = "a_panic_while_closing_still_exits_with_the_failure";
    if scenario().is_some() {
        run_child("withdraw", async |daemon| {
            std::mem::forget(mutants::activate(mutants::Mutant::LastActsPanic));
            daemon.lose(Task::HealthListener).await;
        });
    }
    let (ended, seen) = lose(TEST, "panic", PeerKind::GracefulRestartWithN, true);
    assert_ended_by(&ended, "health_listener");
    assert!(
        ended.stdout.contains("injected panic in the last acts")
            && ended.stdout.contains("closing the BGP sessions panicked"),
        "{}",
        ended.stdout
    );
    assert_eq!(seen, Seen::default());
    // No limit on the time: writing the backtrace takes what the machine gives.
}

/// The runtime's only thread blocks for good, so no timer of the runtime's can
/// fire: the backstop's thread ends the process.
#[test]
fn a_blocked_runtime_still_exits_with_the_failure() {
    const TEST: &str = "a_blocked_runtime_still_exits_with_the_failure";
    if scenario().is_some() {
        run_child("withdraw", async |daemon| {
            std::mem::forget(mutants::activate(mutants::Mutant::LastActsBlock));
            daemon.lose(Task::HealthListener).await;
        });
    }
    let (ended, seen) = lose(TEST, "block", PeerKind::GracefulRestartWithN, true);
    assert_ended_by(&ended, "health_listener");
    assert!(
        ended
            .stdout
            .contains("closing the BGP sessions blocked the daemon"),
        "{}",
        ended.stdout
    );
    assert_eq!(seen, Seen::default());
    assert_in_time(&ended);
}

/// A second task lost while the sessions are being closed, one after whose loss
/// nothing is to be done: the sequence ends there. The daemon still exits for the
/// first, and the second is in the health report beside it. The session never
/// reports that it has closed, so the sequence is under way until its deadline.
#[tokio::test]
async fn a_second_loss_cuts_the_closing_short() {
    let (daemon, _) = start_tuned("shutdown_deadline = 300", |cfg| {
        cfg.peers[0].address = STUCK_PEER.parse().unwrap();
    })
    .await;
    daemon.ready().await;
    // The management API too is lost without ending what goes on.
    daemon.health.abort(Task::ManagementApi);
    let (captured, _guard) = crate::log_capture::capture_all();
    let began = Instant::now();
    // Looks at every turn of the runtime, not every few milliseconds: the
    // sequence, which has its own deadline, must still be under way.
    let closing = async {
        while daemon.told().is_empty() {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(HANG_GUARD, closing).await.unwrap();
    daemon.health.abort(Task::FibWriter);
    let (failure, report) = daemon.fatal().await;
    assert_eq!(failure.cause, Cause::TaskLost(Task::ManagementApi));
    let failed: Vec<_> = report.failed.iter().map(|r| r.reason).collect();
    assert_eq!(failed, ["fib_writer_stopped", "management_api_stopped"]);
    captured.one("closing the BGP sessions was cut short by a second loss");
    assert!(began.elapsed() < FAR_BELOW_A_STOP);
}

/// The tasks that the sequence itself has return are not lost: only the first
/// failure is in the health report, which says "failed" and never "shutting
/// down", and changes are refused meanwhile.
#[tokio::test]
async fn while_closing_the_failure_is_what_health_reports() {
    let (daemon, _) = start_tuned("", |cfg| {
        cfg.peers[0].address = STUCK_PEER.parse().unwrap();
    })
    .await;
    daemon.ready().await;
    daemon.health.abort(Task::ManagementApi);
    daemon.told_something("closing").await;
    let during = daemon.health.report();
    assert_eq!(during.status, Status::Failed);
    let (_, after) = daemon.fatal().await;
    for report in [during, after] {
        assert!(!report.live && !report.ready, "{report:?}");
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].reason, "management_api_stopped");
        assert!(!unmet(&report, "shutting_down"), "{report:?}");
    }
}

/// ADR-027: only a requested `retain` stop is a planned restart. The sequence
/// after a loss is a `retain` one too, and must leave no record, or the next
/// start would claim preserved forwarding after an unplanned end. The control
/// is the stop, which does.
#[tokio::test]
async fn a_loss_is_not_recorded_as_a_planned_restart() {
    for (loss, recorded) in [(true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("planned-restart");
        let (daemon, _) = start_tuned(
            "shutdown_mode = \"retain\"\nforwarding_state_after_restart = true",
            |cfg| cfg.planned_restart_record = Some(record.clone()),
        )
        .await;
        daemon.ready().await;
        if loss {
            daemon.health.abort(Task::ManagementApi);
            let told = Arc::clone(&daemon.told);
            daemon.fatal().await;
            // The sequence ran: this is not an exit at once.
            assert!(matches!(told.lock().unwrap()[0].1, Told::StopForRestart(_)));
        } else {
            daemon.terminated().await;
        }
        assert_eq!(record.exists(), recorded, "loss: {loss}");
    }
}
