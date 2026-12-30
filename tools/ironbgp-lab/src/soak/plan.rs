//! What a run will do and the limits it will be judged by, written to
//! `plan.json` before anything is deployed. The judge reads the limits from
//! there, so they cannot be chosen after the results.

use serde::{Deserialize, Serialize};

/// The workload and how it is watched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Params {
    /// IPv4 routes held throughout (the full table).
    pub routes: usize,
    /// Seconds of cycles. The cycle under way when they end is completed.
    pub duration: f64,
    /// Seconds of steady single changes in each cycle.
    pub steady: f64,
    /// Seconds of bursts in each cycle.
    pub burst: f64,
    /// Seconds without any change in each cycle; the first `settle` of them
    /// are the settling time before the router's table is read.
    pub quiet: f64,
    /// Seconds from the last request to a checkpoint: the declared settling
    /// time.
    pub settle: f64,
    /// Single blocks and unblocks per second, outside the quiet phase.
    pub rate: f64,
    /// Addresses the single changes take turns over.
    pub pool: usize,
    /// They go by the urgent calls (ADR-122), not the single-change ones. A
    /// plan from before there was a choice has no such field.
    #[serde(default)]
    pub urgent: bool,
    /// Burst sizes, taken in turn: each burst withdraws that many routes and
    /// announces them again, with no pause.
    pub burst_sizes: Vec<usize>,
    /// Seconds between bursts.
    pub burst_gap: f64,
    /// Routes per request in a load or a burst.
    pub batch: usize,
    pub seed: u64,
    /// Seconds between samples of the daemon and its process.
    pub sample: f64,
    /// Seconds between reads of the router's session.
    pub router_read: f64,
    /// Probes per second to each probe address.
    pub probe_rate: f64,
    /// Seconds the toggled probe address stays blocked, then unblocked.
    pub toggle: f64,
    /// Probe addresses blocked one by one while each load is being sent. A
    /// plan from before there were any has no such field.
    #[serde(default)]
    pub in_load: usize,
    /// The most routes a second a load is sent at; 0 for as fast as they are
    /// taken, as in every plan from before there was a choice.
    #[serde(default)]
    pub load_rate: f64,
}

/// What each verdict is judged by.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// p99 from request to router, at rest, in milliseconds.
    pub rest_p99_ms: f64,
    /// The same while the full table is being sent.
    pub load_p99_ms: f64,
    /// Fewest changes an interval's p99 is taken over: consecutive cycles
    /// are joined until they hold this many.
    pub latency_samples: usize,
    /// Memory growth between similar phases, in percent.
    pub rss_growth_pct: f64,
    /// The memory budget, as a multiple of the first judged cycles' RSS, that
    /// a steady rise must stay within for `operating_days`.
    pub rss_budget_factor: f64,
    pub operating_days: f64,
    /// Growth of open descriptors and of threads between similar phases.
    pub fd_growth: f64,
    pub thread_growth: f64,
    /// Growth of the daemon's shared attribute sets (and other structure
    /// counts that must return to their level at rest) between similar
    /// phases. Absent from plans written before it: 0.
    #[serde(default)]
    pub structure_growth: f64,
    /// Bytes of ironbgpd's state directory.
    pub state_bytes: u64,
    /// Seconds from a block or unblock at rest to its effect on traffic.
    pub traffic_secs: f64,
    /// The longest gap allowed between two complete samples, in seconds.
    pub sample_gap: f64,
    /// The same for the packet capture's once-a-second mark.
    pub capture_gap: f64,
    /// The same for probes sent.
    pub probe_gap: f64,
    /// The same for reads of the router's session.
    pub router_gap: f64,
    /// The most the wall clock may move against the monotonic clock between
    /// two samples, in milliseconds. (A clock being slewed moves 0.5 ms/s.)
    pub clock_step_ms: f64,
}

impl Limits {
    /// The limits agreed before any run (#286), with the monitor's gaps
    /// derived from how often each record is written.
    #[must_use]
    pub fn agreed(p: &Params) -> Self {
        Limits {
            rest_p99_ms: 100.0,
            load_p99_ms: 500.0,
            latency_samples: 200,
            rss_growth_pct: 5.0,
            rss_budget_factor: 2.0,
            operating_days: 30.0,
            fd_growth: 2.0,
            thread_growth: 2.0,
            structure_growth: 0.0,
            state_bytes: 1024 * 1024,
            traffic_secs: 2.0,
            sample_gap: 3.0 * p.sample,
            capture_gap: 5.0,
            probe_gap: 1.0,
            router_gap: 3.0 * p.router_read,
            clock_step_ms: 5.0 + 0.5 * 3.0 * p.sample,
        }
    }
}

/// One line of the disk estimate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiskItem {
    pub what: String,
    pub bytes: u64,
}

/// The run's plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub schema: String,
    pub started: f64,
    pub params: Params,
    pub limits: Limits,
    /// A deliberate fault, for a negative control.
    pub fault: Option<String>,
    pub disk: Vec<DiskItem>,
    /// The run stops, incomplete, when its directory holds more than this.
    pub disk_limit: u64,
    /// Revision, images, host: what the results belong to.
    pub facts: serde_json::Value,
}

pub const SCHEMA: &str = "ironbgp-lab.soak/1";

/// Tables kept on disk: the first, the last, and up to this many that
/// differed. The others are deleted once compared; their comparison stays.
pub const FAILED_TABLES_KEPT: u64 = 3;

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
/// The most each record should take on disk, from the parameters.
///
/// Sizes per item are upper bounds of the formats: a captured single-route
/// UPDATE is 16 (pcap) + 66 (Ethernet, IP, TCP) + under 70 octets, and its
/// ACK 82; a /32 in a full message is 5 octets, withdrawn or announced, and
/// doubling that covers headers, attributes and ACKs. `table_route`: the
/// octets a route takes in the router's table as kept.
#[must_use]
pub fn disk(p: &Params, table_route: f64) -> Vec<DiskItem> {
    let cycle = (p.steady + p.burst + p.quiet).max(1.0);
    let cycles = (p.duration / cycle).ceil() + 1.0;
    // Loads and checkpoints lengthen a cycle, so this counts too many cycles.
    // But the last one is finished after the duration, its load included, which
    // at a low rate can take longer than all the rest.
    let load = if p.load_rate > 0.0 {
        p.routes as f64 / p.load_rate
    } else {
        0.0
    };
    let secs = p.duration + 2.0 * (cycle + load);
    let mean_burst = p.burst_sizes.iter().sum::<usize>() as f64 / p.burst_sizes.len().max(1) as f64;
    let bursts = cycles * (p.burst / p.burst_gap.max(0.1) + 1.0);
    let singles = p.rate * secs;
    let routes = p.routes as f64;
    let items = [
        (
            "packet capture (session.pcap)",
            singles * 240.0
                + cycles * routes * 10.0
                + bursts * mean_burst * 2.0 * 10.0
                + secs * 200.0,
        ),
        (
            "probe logs (sent.log, recv.log)",
            secs * p.probe_rate * (4 + p.in_load) as f64 * 190.0,
        ),
        (
            "samples and router reads",
            secs / p.sample * 900.0 + secs / p.router_read * 250.0,
        ),
        (
            "requests (ledger)",
            (singles
                + (cycles * routes + bursts * 2.0 * mean_burst) / p.batch.max(1) as f64
                + bursts * 2.0)
                * 320.0,
        ),
        ("ironbgpd's log", 1.0e6 + secs * 60.0),
        (
            "router tables kept",
            (2 + FAILED_TABLES_KEPT) as f64 * (routes + p.pool as f64) * table_route,
        ),
    ];
    items
        .into_iter()
        .map(|(what, b)| DiskItem {
            what: what.to_owned(),
            bytes: b as u64,
        })
        .collect()
}

impl Params {
    /// Whether phases from `start` to `end` are as long as was asked for. The
    /// workload stops by it and the judge counts by it: the checkpoint after the
    /// last phase is in neither.
    #[must_use]
    pub fn long_enough(&self, start: f64, end: f64) -> bool {
        end - start >= self.duration
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn params() -> Params {
        Params {
            routes: 1000,
            duration: 100.0,
            steady: 10.0,
            burst: 5.0,
            quiet: 5.0,
            settle: 2.0,
            rate: 10.0,
            pool: 100,
            urgent: false,
            burst_sizes: vec![10, 100],
            burst_gap: 1.0,
            batch: 100,
            seed: 1,
            sample: 1.0,
            router_read: 5.0,
            probe_rate: 20.0,
            toggle: 2.0,
            in_load: 2,
            load_rate: 0.0,
        }
    }

    /// The first and last times of the phases of the run of 2026-12-24: 22 ms
    /// short of 900 s, though its last checkpoint ended after them.
    #[test]
    fn a_run_is_as_long_as_its_phases() {
        let p = Params {
            duration: 900.0,
            ..params()
        };
        let (start, end) = (1_798_147_725.334_587, 1_798_148_625.312_089_7);
        assert!(!p.long_enough(start, end));
        assert!(p.long_enough(start, start + 900.0));
        assert!(p.long_enough(start, end + 100.0));
    }

    #[test]
    fn the_agreed_limits_are_the_published_ones() {
        // docs/src/performance/load-tests.md, "The limits".
        let l = Limits::agreed(&params());
        assert!((l.rest_p99_ms - 100.0).abs() < f64::EPSILON);
        assert!((l.load_p99_ms - 500.0).abs() < f64::EPSILON);
        assert!((l.rss_growth_pct - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn the_disk_estimate_grows_with_duration_and_routes() {
        let total = |p: &Params| disk(p, 110.0).iter().map(|d| d.bytes).sum::<u64>();
        let small = params();
        let long = Params {
            duration: 1000.0,
            ..small.clone()
        };
        let big = Params {
            routes: 1_000_000,
            ..small.clone()
        };
        assert!(total(&long) > 4 * total(&small));
        assert!(total(&big) > 100 * total(&small));
        // At 1 route a second the load alone outlasts the run several times, and
        // probes and samples go on through it.
        let slow = Params {
            load_rate: 1.0,
            ..small.clone()
        };
        let evidence = |p: &Params| disk(p, 110.0)[1].bytes;
        assert!(evidence(&slow) > 4 * evidence(&small));
        // Five tables of 1,100 routes, 1,000 octets a route more.
        let more: u64 = disk(&small, 1110.0).iter().map(|d| d.bytes).sum();
        assert_eq!(more - total(&small), 5_500_000);
    }

    /// A run made before blocks were timed during a load can still be judged.
    #[test]
    fn a_plan_without_blocks_in_a_load_had_none() {
        let mut json = serde_json::to_value(params()).unwrap();
        assert!(json.as_object_mut().unwrap().remove("in_load").is_some());
        let read: Params = serde_json::from_value(json).unwrap();
        assert_eq!(read.in_load, 0);
    }

    /// One made before `--load-rate` sent its loads as fast as it could.
    #[test]
    fn a_plan_without_a_load_rate_had_none() {
        let mut json = serde_json::to_value(params()).unwrap();
        assert!(json.as_object_mut().unwrap().remove("load_rate").is_some());
        let read: Params = serde_json::from_value(json).unwrap();
        assert!(read.load_rate.abs() < f64::EPSILON);
    }

    /// A run made before `--urgent` can still be judged: it used the
    /// single-change calls.
    #[test]
    fn a_plan_without_the_urgent_choice_used_the_single_change_calls() {
        let mut json = serde_json::to_value(params()).unwrap();
        assert!(json.as_object_mut().unwrap().remove("urgent").is_some());
        let read: Params = serde_json::from_value(json).unwrap();
        assert!(!read.urgent);
    }
}
