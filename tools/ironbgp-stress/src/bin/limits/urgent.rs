//! Urgent blocks, made all through a run: one every so often, each a single
//! `OriginateRoute` of a prefix of its own on a connection of its own, timed
//! until the receiver has it, then withdrawn.
//!
//! They start on a fixed schedule whether or not earlier ones have arrived, and
//! are timed from when they were due. Waiting for one before starting the next
//! would leave out the blocks an operator would have made meanwhile, which are
//! the slow ones.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ironbgp_client::IronbgpClient;
use tokio::{sync::oneshot, task::JoinHandle, time::MissedTickBehavior};

use crate::{
    client,
    host::quantile,
    ledger::Outcome,
    receiver::{Receiver, Seen},
    workload::{Afi, change_prefix_of},
};

/// What became of one block or unblock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    Arrived(Instant),
    /// The session ended first.
    SessionLost,
    /// Not at the receiver by the deadline.
    Missing,
    /// The daemon answered with an error, or not at all.
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Sample {
    pub block: bool,
    pub due: Instant,
    /// When the request left the client.
    pub sent: Instant,
    pub fate: Fate,
}

#[derive(Clone, Copy)]
pub struct Plan {
    pub afi: Afi,
    pub every: Duration,
    /// How long a change may take before it counts as missing.
    pub deadline: Duration,
    /// For the negative control: every block leaves this late.
    pub hold_back: Option<Duration>,
}

pub struct Urgent {
    samples: Arc<Mutex<Vec<Sample>>>,
    stop: Arc<AtomicBool>,
    task: JoinHandle<()>,
    next: Arc<Mutex<u32>>,
}

impl Urgent {
    /// Starts making blocks, from the `first`-th prefix on.
    pub fn start(plan: Plan, client: IronbgpClient, receiver: Arc<Receiver>, first: u32) -> Self {
        let samples = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(Mutex::new(first));
        let task = tokio::spawn({
            let (samples, stop, next) =
                (Arc::clone(&samples), Arc::clone(&stop), Arc::clone(&next));
            async move {
                let mut tick = tokio::time::interval(plan.every);
                tick.set_missed_tick_behavior(MissedTickBehavior::Burst);
                let mut pairs = tokio::task::JoinSet::new();
                loop {
                    let due = tick.tick().await.into_std();
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let k = {
                        let mut next = next.lock().expect("lock");
                        *next += 1;
                        *next - 1
                    };
                    let pair = pair(plan, client.clone(), Arc::clone(&receiver), k, due);
                    let samples = Arc::clone(&samples);
                    pairs.spawn(async move {
                        let done = pair.await;
                        samples.lock().expect("lock").extend(done);
                    });
                    while pairs.try_join_next().is_some() {}
                }
                while pairs.join_next().await.is_some() {}
            }
        });
        Self {
            samples,
            stop,
            task,
            next,
        }
    }

    /// Stops making blocks, waits for the last ones to be gone again, and
    /// returns every sample with the next unused prefix.
    pub async fn finish(self) -> (Vec<Sample>, u32) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.task.await;
        let samples = std::mem::take(&mut *self.samples.lock().expect("lock"));
        let next = *self.next.lock().expect("lock");
        (samples, next)
    }

    /// Stops at once. Returns when nothing of it is left running.
    pub async fn abandon(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn pair(
    plan: Plan,
    mut client: IronbgpClient,
    receiver: Arc<Receiver>,
    k: u32,
    due: Instant,
) -> Vec<Sample> {
    let len = match plan.afi {
        Afi::Ipv4 => 32,
        Afi::Ipv6 => 128,
    };
    let prefix = (change_prefix_of(plan.afi, k), len);
    let mut out = Vec::new();
    if let Some(late) = plan.hold_back {
        tokio::time::sleep(late).await;
    }
    for block in [true, false] {
        let seen = receiver.next(prefix, block);
        let sent = Instant::now();
        let due = if block { due } else { sent };
        let want = block.then_some(0);
        let outcome = client::change(&mut client, prefix, want, plan.deadline).await;
        let fate = match outcome {
            Outcome::Applied => arrival(seen, due + plan.deadline).await,
            Outcome::Refused(e) | Outcome::Unknown(e) => Fate::Failed(e),
        };
        out.push(Sample {
            block,
            due,
            sent,
            fate,
        });
    }
    out
}

async fn arrival(seen: oneshot::Receiver<Seen>, by: Instant) -> Fate {
    match tokio::time::timeout_at(by.into(), seen).await {
        Ok(Ok(Seen::At(t))) => Fate::Arrived(t),
        Ok(Ok(Seen::SessionLost)) => Fate::SessionLost,
        Ok(Err(_)) | Err(_) => Fate::Missing,
    }
}

/// Whether every block and unblock was applied, and what the daemon answered
/// the first that was not. An unblock that failed leaves its route in place,
/// which without this would show only as a stale route.
pub fn answers(samples: &[Sample]) -> (bool, String) {
    let failed = |block| {
        let of_kind = samples.iter().filter(move |s| s.block == block);
        of_kind.filter_map(|s| match &s.fate {
            Fate::Failed(why) => Some(why),
            _ => None,
        })
    };
    let (blocks, unblocks) = (failed(true).count(), failed(false).count());
    let detail = format!(
        "{} requests, {blocks} blocks and {unblocks} unblocks failed",
        samples.len()
    );
    match failed(true).chain(failed(false)).next() {
        None => (true, detail),
        Some(first) => (false, format!("{detail} (first: {first})")),
    }
}

/// The blocks due in one span, judged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Latency {
    /// Blocks timed, those that never arrived among them.
    pub count: usize,
    /// Milliseconds, nearest rank. Infinite if that block never arrived.
    pub p50: f64,
    pub p99: f64,
    pub max: f64,
    /// Blocks that waited while there was no session. Not in the figures: the
    /// time is the outage's.
    pub in_outage: usize,
    /// The longest any block was late in leaving the client.
    pub client_late: f64,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Judges the blocks (or the unblocks) due from `from` to `to`. `outages` are
/// the spans without a session; one still open has no end.
pub fn latency(
    samples: &[Sample],
    block: bool,
    (from, to): (Instant, Instant),
    outages: &[(Instant, Option<Instant>)],
) -> Latency {
    let mut l = Latency::default();
    let mut times = Vec::new();
    for s in samples {
        if s.block != block || s.due < from || s.due > to {
            continue;
        }
        l.client_late = l
            .client_late
            .max(ms(s.sent.saturating_duration_since(s.due)));
        let arrived = match s.fate {
            Fate::Arrived(t) => Some(t),
            Fate::SessionLost => {
                l.in_outage += 1;
                continue;
            }
            Fate::Missing | Fate::Failed(_) => None,
        };
        let waited = |&(down, up): &(Instant, Option<Instant>)| {
            arrived.is_none_or(|t| down <= t) && up.is_none_or(|up| up >= s.due)
        };
        if arrived.is_some() && outages.iter().any(waited) {
            l.in_outage += 1;
            continue;
        }
        times.push(arrived.map_or(f64::INFINITY, |t| ms(t.saturating_duration_since(s.due))));
    }
    l.count = times.len();
    l.p50 = quantile(&mut times, 0.5).unwrap_or(f64::NAN);
    l.p99 = quantile(&mut times, 0.99).unwrap_or(f64::NAN);
    l.max = quantile(&mut times, 1.0).unwrap_or(f64::NAN);
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block due at `due` ms that arrived `took` ms later, or never.
    fn block(t0: Instant, due: u64, took: Option<u64>) -> Sample {
        let due = t0 + Duration::from_millis(due);
        Sample {
            block: true,
            due,
            sent: due + Duration::from_millis(1),
            fate: took.map_or(Fate::Missing, |ms| {
                Fate::Arrived(due + Duration::from_millis(ms))
            }),
        }
    }

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// Of 200 blocks taking 1 to 200 ms, the nearest-rank p50 is the 100th and
    /// the p99 the 198th.
    #[test]
    fn percentiles_are_nearest_rank_over_the_blocks_due_in_the_span() {
        let t0 = Instant::now();
        let mut s: Vec<_> = (1..=200).map(|i| block(t0, i, Some(i))).collect();
        s.push(block(t0, 900, Some(5_000)));
        let l = latency(&s, true, (t0, at(t0, 500)), &[]);
        assert_eq!((l.count, l.in_outage), (200, 0));
        assert_eq!((l.p50, l.p99, l.max), (100.0, 198.0, 200.0));
        assert_eq!(l.client_late, 1.0);
        assert_eq!(latency(&s, false, (t0, at(t0, 500)), &[]).count, 0);
    }

    #[test]
    fn a_block_that_never_arrived_is_the_slowest_not_left_out() {
        let t0 = Instant::now();
        let mut s: Vec<_> = (0..99).map(|i| block(t0, i, Some(1))).collect();
        s.push(block(t0, 99, None));
        let l = latency(&s, true, (t0, at(t0, 500)), &[]);
        assert_eq!((l.count, l.p99, l.max), (100, 1.0, f64::INFINITY));
        s.push(block(t0, 100, None));
        // The 100th of 101 is now one of the two that never came.
        assert_eq!(latency(&s, true, (t0, at(t0, 500)), &[]).p99, f64::INFINITY);
    }

    #[test]
    fn a_change_that_failed_is_reported_with_the_answer() {
        let t0 = Instant::now();
        let mut s = vec![block(t0, 0, Some(1)), block(t0, 1, None)];
        assert!(
            answers(&s).0,
            "a block that did not arrive was still applied"
        );
        s.push(Sample {
            block: false,
            fate: Fate::Failed("Unavailable: gone".into()),
            ..block(t0, 2, None)
        });
        assert_eq!(
            answers(&s),
            (
                false,
                "3 requests, 0 blocks and 1 unblocks failed (first: Unavailable: gone)".into()
            )
        );
    }

    /// Down from 100 ms to 300 ms.
    #[test]
    fn a_block_that_waited_for_a_session_is_counted_apart() {
        let t0 = Instant::now();
        let outage = [(at(t0, 100), Some(at(t0, 300)))];
        let s = [
            block(t0, 50, Some(10)),   // there before it
            block(t0, 90, Some(400)),  // sent before, arrived after
            block(t0, 200, Some(150)), // sent while down
            block(t0, 310, Some(20)),  // on the new session
            block(t0, 320, None),      // never: not excused by the outage
        ];
        let l = latency(&s, true, (t0, at(t0, 500)), &outage);
        assert_eq!((l.count, l.in_outage), (3, 2));
        assert_eq!((l.p50, l.max), (20.0, f64::INFINITY));
    }
}
