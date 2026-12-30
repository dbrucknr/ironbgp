//! What the daemon still does once a required task was lost (ADR-120).
//!
//! Where the lost task had no part in it, the sessions are closed as for a
//! planned restart ([`Ending::TaskLost`]) and the kernel writer finishes what it
//! was asked: the sequence of `shutdown::coordinator`, over the same ports. For
//! the other tasks nothing is done ([`Task::last_acts`]).
//!
//! It is a courtesy, never a condition for the exit. The process ends with the
//! same failure and status 1 whatever happens here, so every way in which it
//! can go wrong only cuts it short:
//!
//! | What | What ends it |
//! |---|---|
//! | a peer, a task or a lock that never answers | the deadline, inside `shut_down` |
//! | the loss of a task that leaves nothing to be done | the supervisor, which goes on watching |
//! | a panic, a poisoned lock among the causes | `catch_unwind` |
//! | a thread that blocks, and with it perhaps the runtime's clock | [`Backstop`], a thread of its own |
//!
//! Cut short at any point, it leaves what an exit without it leaves: the peers
//! see their connections end, and the kernel routes stay, each named by the
//! journal before it is written (`fib::journal`), for the next start to remove.
//!
//! [`Task::last_acts`]: crate::supervision::Task::last_acts

use std::{
    panic::AssertUnwindSafe,
    sync::mpsc::{RecvTimeoutError, Sender, channel},
    time::Duration,
};

use futures::FutureExt as _;

use super::bootstrap::Exit;
use crate::{
    shutdown::{
        ShutdownDeadline,
        coordinator::{Kernel, Management, Sessions, shut_down},
        policy::Ending,
    },
    supervision::{FatalFailure, LastActs, Supervisor},
};

/// Does what `failure` leaves to be done, and returns within `deadline`; a
/// runtime that no longer runs is ended by the [`Backstop`]. The caller exits
/// with `failure`.
pub(super) async fn perform(
    failure: &FatalFailure,
    supervisor: &mut Supervisor,
    deadline: ShutdownDeadline,
    management: &impl Management,
    sessions: &impl Sessions,
    kernel: &impl Kernel,
) {
    if let LastActs::Nothing(why) = failure.last_acts() {
        tracing::warn!(why, "exiting without closing the BGP sessions");
        return;
    }
    let _backstop = match Backstop::start(deadline.total() + margin(), failure.clone()) {
        Ok(backstop) => backstop,
        Err(error) => {
            tracing::warn!(%error, "exiting without closing the BGP sessions: no thread to bound it");
            return;
        }
    };
    tracing::warn!(
        deadline_ms = deadline.total().as_millis(),
        "closing the BGP sessions as for a restart before exiting"
    );
    supervisor.expect_returns();
    let closing = AssertUnwindSafe(async {
        #[cfg(test)]
        injected();
        shut_down(deadline, Ending::TaskLost, management, sessions, kernel).await
    })
    .catch_unwind();
    tokio::select! {
        // A loss that is already known is seen before the next step.
        biased;
        second = second_loss(supervisor) => {
            tracing::error!(%second, "closing the BGP sessions was cut short by a second loss");
        }
        closed = closing => match closed {
            Ok(report) if report.complete() => tracing::info!(
                sessions = ?report.sessions,
                kernel = ?report.kernel,
                elapsed_ms = report.elapsed.as_millis(),
                "BGP sessions closed"
            ),
            Ok(report) => tracing::error!(
                sessions = ?report.sessions,
                kernel = ?report.kernel,
                elapsed_ms = report.elapsed.as_millis(),
                "BGP sessions not all closed within the deadline"
            ),
            // The panic hook has logged what and where (ADR-098).
            Err(_) => tracing::error!("closing the BGP sessions panicked"),
        }
    }
}

/// The loss of a task after which nothing more is to be done.
async fn second_loss(supervisor: &mut Supervisor) -> FatalFailure {
    loop {
        let failure = supervisor.run().await;
        if matches!(failure.last_acts(), LastActs::Nothing(_)) {
            return failure;
        }
    }
}

/// How long past the deadline the [`Backstop`] waits: for the runtime to notice
/// the deadline itself on a busy machine. Firing early would only cut the
/// sequence short.
const MARGIN: Duration = Duration::from_secs(1);

fn margin() -> Duration {
    // It ends the process, and with it every other test in it: only for a
    // child process that expects that. Nor for the panic, whose backtrace has
    // taken 9 s on a starved machine: the test is of what comes after it.
    #[cfg(test)]
    if std::env::var_os(crate::panic_hook::tests::CHILD).is_none()
        || super::mutants::active(super::mutants::Mutant::LastActsPanic)
    {
        return Duration::from_secs(600);
    }
    MARGIN
}

/// Ends the process with the failure if it is not dropped in time. A thread, not
/// a task: a runtime whose threads are all blocked fires no timer.
struct Backstop {
    _in_time: Sender<()>,
}

impl Backstop {
    fn start(limit: Duration, failure: FatalFailure) -> std::io::Result<Self> {
        let (in_time, dropped) = channel::<()>();
        std::thread::Builder::new()
            .name("exit-backstop".to_owned())
            .spawn(move || {
                if dropped.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                    tracing::error!("closing the BGP sessions blocked the daemon");
                    crate::log_output::exit(crate::exit_status(Exit::Failed(failure)));
                }
            })?;
        Ok(Self { _in_time: in_time })
    }
}

/// The faults a test puts into the sequence.
#[cfg(test)]
fn injected() {
    use super::mutants::{Mutant, active};
    assert!(
        !active(Mutant::LastActsPanic),
        "injected panic in the last acts"
    );
    while active(Mutant::LastActsBlock) {
        std::thread::park();
    }
}
