//! The deliberate faults of the negative controls: each breaks one thing a
//! verdict watches, and must fail that verdict.

use serde::Serialize;

use super::judge;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
    /// One route of the full table is on the controller's list and never
    /// sent.
    DropRoute,
    /// One route is sent with a community the list does not have.
    WrongAttribute,
    /// The router refuses one route it was sent.
    RemoveAtRouter,
    /// The router forwards to the blocked probe address for a second.
    LeakProbe,
    /// One single change in ten reaches ironbgpd late, by more than the limit.
    Delay,
    /// The router resets the session.
    SessionReset,
    /// Routes the controller's list does not have, IPv6, more every cycle:
    /// memory that ironbgpd really holds and nobody asked for.
    MemoryGrowth,
    /// A request larger than ironbgpd takes, which it refuses with a warning.
    UnknownWarn,
    /// Nothing reads ironbgpd's log for a while, at debug level.
    LogLoss,
    /// The packet capture ends early.
    StopCapture,
    /// The sampler pauses.
    StopSampler,
    /// ironbgpd is killed.
    KillDaemon,
    /// The run is asked to stop after its second cycle.
    StopEarly,
}

impl Fault {
    /// The verdict it must fail.
    #[must_use]
    pub fn must_fail(self) -> &'static str {
        match self {
            Fault::DropRoute | Fault::WrongAttribute | Fault::RemoveAtRouter => judge::ROUTES,
            Fault::LeakProbe => judge::BLOCKING,
            Fault::Delay => judge::LATENCY,
            Fault::SessionReset => judge::SESSIONS,
            Fault::MemoryGrowth => judge::MEMORY,
            Fault::UnknownWarn | Fault::LogLoss => judge::LOGS,
            Fault::StopCapture | Fault::StopSampler => judge::MONITOR,
            Fault::KillDaemon => judge::PROCESS,
            Fault::StopEarly => judge::COMPLETE,
        }
    }

    /// Verdicts the same fault also breaks, if they fail: what it really
    /// does to the run, and no flaw of the control. Any other failure is.
    #[must_use]
    pub fn may_fail(self) -> &'static [&'static str] {
        match self {
            // The router asks for the table again when its policy changes
            // (RFC 2918): routes sent that no request asked for. And every
            // later arrival is missing from a capture that has ended.
            Fault::RemoveAtRouter | Fault::StopCapture => &[judge::LATENCY],
            // Routes sent again, addresses unblocked while it is down, and
            // the NOTIFICATION in the log.
            Fault::SessionReset => &[judge::LATENCY, judge::BLOCKING, judge::LOGS],
            Fault::KillDaemon => &judge::ALL,
            // Not enough cycles for what is judged between cycles, no last
            // checkpoint, and the address blocked throughout never unblocked.
            Fault::StopEarly => &[
                judge::ROUTES,
                judge::BLOCKING,
                judge::LATENCY,
                judge::MEMORY,
                judge::RESOURCES,
            ],
            _ => &[],
        }
    }

    #[must_use]
    pub fn name(self) -> String {
        clap::ValueEnum::to_possible_value(&self)
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default()
    }
}
