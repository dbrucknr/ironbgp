//! The files a run writes, one JSON object per line, and how they are read
//! back. A line that does not parse is an error: a torn or foreign record is
//! missing data, which never passes.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const PLAN: &str = "plan.json";
pub const REQUESTS: &str = "requests.jsonl";
pub const PHASES: &str = "phases.jsonl";
pub const SAMPLES: &str = "samples.jsonl";
pub const ROUTER: &str = "router.jsonl";
pub const CHECKPOINTS: &str = "checkpoints.jsonl";
pub const PROCESS: &str = "logs/process.jsonl";
pub const LOG: &str = "logs/ironbgpd.log";
pub const CAPTURE: &str = "capture/session.pcap";
pub const TCPDUMP: &str = "capture/tcpdump.stderr";
pub const SENT: &str = "probes/sent.log";
pub const RECV: &str = "probes/recv.log";
pub const REVIEWED: &str = "reviewed-log-types.tsv";
pub const END: &str = "end.json";

/// Which addresses a request is about (`model::net`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Set {
    /// The full table.
    Bulk,
    /// The single changes' addresses.
    Pool,
    /// The probe address blocked for the whole run.
    Held,
    /// The probe address blocked and unblocked in turn.
    Toggle,
    /// The probe addresses blocked one by one while a load is being sent.
    InLoad,
}

/// One request, recorded with the host time just before its RPC is sent:
/// `count` members of `set`, from `first` in steps of `step`, modulo the
/// set's size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    pub seq: u64,
    pub t: f64,
    pub set: Set,
    pub announce: bool,
    pub first: usize,
    pub step: usize,
    pub count: usize,
    /// Which attributes (`model::attrs`); 0 in a withdrawal.
    pub version: u16,
}

/// `requests.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
pub enum Request {
    Ask(Ask),
    /// The daemon's answer to request `seq`.
    Answer {
        seq: u64,
        t: f64,
        error: Option<String>,
        /// How many times it was refused with `ABORTED` and sent again.
        #[serde(default, skip_serializing_if = "is_zero")]
        refused: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhaseKind {
    /// Every route announced with new attributes, singles running.
    Load,
    /// Singles and the toggled probe address only.
    Steady,
    /// Bursts, singles running.
    Burst,
    /// No change at all.
    Quiet,
}

/// One finished phase of one cycle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Phase {
    pub cycle: usize,
    pub kind: PhaseKind,
    pub start: f64,
    pub end: f64,
}

/// One sample of the daemon and its process. A value that could not be read
/// is absent, and the sample then does not count as one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub t: f64,
    /// The monotonic clock, from an arbitrary start.
    pub mono: f64,
    /// ironbgpd's own metrics, summed over their labels.
    pub daemon: BTreeMap<String, f64>,
    /// `lab/common/hosts/procmon.py`'s, for the ironbgpd process.
    pub process: BTreeMap<String, f64>,
    /// Bytes in ironbgpd's state directory, and the files there.
    pub state_bytes: Option<u64>,
    pub state_files: Vec<String>,
    pub errors: Vec<String>,
}

/// The metrics a complete sample holds, from ironbgpd.
pub const DAEMON_NEEDED: [&str; 11] = [
    "ironbgpd_bgp_session_up",
    "ironbgpd_bgp_sessions_established_total",
    "ironbgpd_bgp_originated_routes",
    "ironbgpd_bgp_adj_rib_out_prefixes",
    "ironbgpd_log_queue_bytes",
    "ironbgpd_bgp_outbound_pending_prefixes",
    "ironbgpd_bgp_outbound_oldest_pending_seconds",
    "ironbgpd_bgp_outbound_walk_prefixes_remaining",
    "ironbgpd_originated_routes_refused_total",
    "ironbgpd_log_lines_dropped_total",
    "ironbgpd_task_failures_total",
];
/// Kept when present: the first appears with its first event, the others
/// with a build that has them.
pub const DAEMON_OPTIONAL: [&str; 6] = [
    "ironbgpd_bgp_sessions_terminated_total",
    "ironbgpd_panics_total",
    SHARED_SETS,
    ATTRIBUTE_RECORDS,
    PEER_SLOTS,
    ALLOCATED,
];
/// Distinct shared attribute sets, received and originated (ADR-025,
/// ADR-104): at rest, the same in every cycle.
pub const SHARED_SETS: &str = "ironbgpd_rib_shared_attribute_sets";
/// Distinct attribute records the stored routes share (ADR-113): at rest, the
/// same in every cycle.
pub const ATTRIBUTE_RECORDS: &str = "ironbgpd_rib_attribute_records";
/// Loc-RIB peer slots, in use and allocated, summed over both families
/// (ADR-105): at rest, the same in every cycle.
pub const PEER_SLOTS: &str = "ironbgpd_rib_peer_slots";
/// Memory the daemon has allocated and not freed. Recorded to explain a rise
/// in [`RSS`], and not judged.
pub const ALLOCATED: &str = "ironbgpd_memory_allocated_bytes";
pub const RSS: &str = "ironbgp_lab_process_resident_bytes";
pub const CPU: &str = "ironbgp_lab_process_cpu_seconds_total";
pub const THREADS: &str = "ironbgp_lab_process_threads";
pub const FDS: &str = "ironbgp_lab_process_open_fds";
pub const FOUND: &str = "ironbgp_lab_process_found";
/// The metrics a complete sample holds, from procmon.
pub const PROCESS_NEEDED: [&str; 5] = [RSS, CPU, THREADS, FDS, FOUND];

impl Sample {
    /// Whether everything that must be in a sample is.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.errors.is_empty()
            && self.state_bytes.is_some()
            && DAEMON_NEEDED.iter().all(|k| self.daemon.contains_key(*k))
            && PROCESS_NEEDED.iter().all(|k| self.process.contains_key(*k))
    }
}

/// One read of the session at the router.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouterRead {
    pub t: f64,
    pub error: Option<String>,
    pub state: String,
    pub established_count: u64,
    pub local_port: u16,
    pub remote_port: u16,
    pub uptime_secs: u64,
}

/// The router's table against the controller's list, once.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub label: String,
    pub t: f64,
    /// Seconds since the last request was answered.
    pub settled: f64,
    /// Why the table could not be read, if it could not.
    pub error: Option<String>,
    pub expected: usize,
    pub held: usize,
    pub missing: usize,
    pub extra: usize,
    pub wrong_attributes: usize,
    pub examples: Vec<String>,
    /// ironbgpd's own count of originated IPv4 routes.
    pub originated: Option<u64>,
    /// The table, if it was kept.
    pub table: Option<String>,
}

impl Checkpoint {
    /// Every way this checkpoint is not an exact match.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(e) = &self.error {
            out.push(format!("table not read: {e}"));
            return out;
        }
        if self.missing + self.extra + self.wrong_attributes > 0 {
            out.push(format!(
                "{} missing, {} not asked for, {} with wrong attributes, of {}: {}",
                self.missing,
                self.extra,
                self.wrong_attributes,
                self.expected,
                self.examples.join("; ")
            ));
        }
        if self.originated != Some(self.expected as u64) {
            out.push(format!(
                "ironbgpd originates {:?} routes, the controller asked for {}",
                self.originated, self.expected
            ));
        }
        out
    }
}

/// `logs/process.jsonl`, written by the speaker's entrypoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessEvent {
    pub t: f64,
    /// `start` or `exit`.
    pub event: String,
    pub status: Option<i32>,
}

/// `end.json`: written last, when the run ended as it should have.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct End {
    /// When the monitored window began and ended: after the session was
    /// established, and before the final stop.
    pub from: f64,
    pub until: f64,
    pub cycles: usize,
    /// Why the run stopped early, if it did.
    pub stopped: Option<String>,
}

/// Appends records to one file, each flushed as it is written.
pub struct Writer {
    file: std::fs::File,
}

impl Writer {
    /// # Errors
    ///
    /// When the file cannot be created.
    pub fn create(path: &Path) -> Result<Self, String> {
        std::fs::File::create(path)
            .map(|file| Self { file })
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// # Errors
    ///
    /// When the record cannot be written whole.
    pub fn put(&mut self, record: &impl Serialize) -> Result<(), String> {
        let mut line = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.file.write_all(&line).map_err(|e| e.to_string())
    }
}

/// Reads a whole JSON-lines file.
///
/// # Errors
///
/// When it is absent or any line is not a record.
pub fn read<T: DeserializeOwned>(dir: &Path, rel: &str) -> Result<Vec<T>, String> {
    let file = std::fs::File::open(dir.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
    BufReader::new(file)
        .lines()
        .enumerate()
        .map(|(n, line)| {
            let line = line.map_err(|e| format!("{rel}: {e}"))?;
            serde_json::from_str(&line).map_err(|e| format!("{rel} line {}: {e}", n + 1))
        })
        .collect()
}

/// Reads a JSON file.
///
/// # Errors
///
/// When it is absent or does not parse.
pub fn read_one<T: DeserializeOwned>(dir: &Path, rel: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(dir.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{rel}: {e}"))
}

/// The longest time without an observation in `[from, until]`, its ends
/// included: an observer that started late or stopped early has a gap there.
/// Returns the gap and where it began.
#[must_use]
pub fn longest_gap(times: impl IntoIterator<Item = f64>, from: f64, until: f64) -> (f64, f64) {
    let (mut last, mut worst) = (from, (0.0, from));
    for t in times {
        if t <= last {
            continue;
        }
        let t = t.min(until);
        if t - last > worst.0 {
            worst = (t - last, last);
        }
        last = t;
    }
    if until - last > worst.0 {
        worst = (until - last, last);
    }
    worst
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_is_found_at_either_end_and_in_the_middle() {
        let near = |a: (f64, f64), b: (f64, f64)| {
            assert!(
                (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9,
                "{a:?}"
            );
        };
        near(longest_gap([1.0, 2.0, 7.0, 8.0], 0.0, 9.0), (5.0, 2.0));
        near(longest_gap([6.0, 7.0], 0.0, 8.0), (6.0, 0.0));
        near(longest_gap([1.0, 2.0], 0.0, 9.0), (7.0, 2.0));
        // No observation at all: the whole window.
        near(longest_gap([], 0.0, 9.0), (9.0, 0.0));
        // Observations outside the window do not fill it.
        near(longest_gap([-5.0, 20.0], 0.0, 9.0), (9.0, 0.0));
    }

    #[test]
    fn a_sample_with_anything_missing_is_not_complete() {
        let mut s = Sample {
            state_bytes: Some(0),
            ..Sample::default()
        };
        for k in DAEMON_NEEDED {
            s.daemon.insert(k.into(), 1.0);
        }
        for k in PROCESS_NEEDED {
            s.process.insert(k.into(), 1.0);
        }
        assert!(s.complete());
        let mut x = s.clone();
        x.process.remove(FDS);
        assert!(!x.complete());
        let mut x = s.clone();
        x.errors.push("timeout".into());
        assert!(!x.complete());
        s.state_bytes = None;
        assert!(!s.complete());
    }

    #[test]
    fn a_checkpoint_that_was_not_read_or_not_counted_is_a_problem() {
        let ok = Checkpoint {
            expected: 5,
            held: 5,
            originated: Some(5),
            ..Checkpoint::default()
        };
        assert!(ok.problems().is_empty());
        for bad in [
            Checkpoint {
                missing: 1,
                ..ok.clone()
            },
            Checkpoint {
                extra: 1,
                ..ok.clone()
            },
            Checkpoint {
                wrong_attributes: 1,
                ..ok.clone()
            },
            Checkpoint {
                originated: None,
                ..ok.clone()
            },
            Checkpoint {
                error: Some("x".into()),
                ..ok.clone()
            },
        ] {
            assert_eq!(bad.problems().len(), 1, "{bad:?}");
        }
    }
}
