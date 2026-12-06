//! Differential test of the observe lab's live probe exporter
//! (`lab/observe/hosts/probe_exporter.py`) against `probe::block_window`, the
//! judgement this crate makes of a run.
//!
//! `lab/observe/hosts/differential.py` generates seeded random probe streams
//! (ticks straddling an RPC, receipts long after the unblock, reordering,
//! losses, leaks, late marks), feeds each to the exporter, and prints the
//! streams with the exporter's judgement. This test judges the same probes
//! with `block_window` and requires the same counts: the sum of deliveries
//! after the block over the replay's windows, and, per window, the probes
//! sent, delivered and delivered after the first loss.
//!
//! Every replay must match. Each datagram carries the send times of the last
//! few ticks (`probe.py send --history`, as the lab sends), so the sink knows
//! where a lost target probe sat. A replay marked `invisible` lost every
//! datagram that carried some lost target's send time; the tally reports those
//! and how many replays under-report (fewer deliveries after the block than
//! `block_window`: a hidden leak). See differential.py.
//!
//! Needs `python3` on PATH (the CI runners have it). Environment:
//! `PV_LAB_EXPORTER` (another copy of the exporter, to check that this test
//! catches an earlier version's bugs), `PV_LAB_DIFF_REPLAYS` (default 3000),
//! `PV_LAB_DIFF_SEED` (default 1), `PV_LAB_DIFF_HISTORY` (ticks of history per
//! datagram, default 4; 0 replays without it, as probe.py sends by default
//! and as exporters before it took one). Run with `--nocapture` to see the
//! tally.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

use pathvector_lab::probe::{Probe, block_window};
use serde::Deserialize;

#[derive(Deserialize)]
struct Record {
    replay: u64,
    /// Send time of each target probe, indexed by seq: the sender's log.
    sent: Vec<f64>,
    /// Receive time of each target probe received, by seq.
    received: HashMap<String, f64>,
    /// (block RPC, unblock RPC) of each window.
    windows: Vec<(f64, f64)>,
    exporter_after: usize,
    /// (sent, delivered, delivered after the first loss) per window, if the
    /// exporter keeps windows.
    exporter_windows: Option<Vec<(usize, usize, usize)>>,
    invisible: bool,
    stats: HashMap<String, u64>,
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn probes(r: &Record) -> Vec<Probe> {
    (0_u64..)
        .zip(&r.sent)
        .map(|(seq, &sent)| Probe {
            seq,
            sent,
            received: r.received.get(&seq.to_string()).copied(),
        })
        .collect()
}

#[test]
fn exporter_counts_match_block_window() {
    let root = repo();
    let script = root.join("lab/observe/hosts/differential.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&script)
        .arg("--replays")
        .arg(std::env::var("PV_LAB_DIFF_REPLAYS").unwrap_or_else(|_| "3000".into()))
        .arg("--seed")
        .arg(std::env::var("PV_LAB_DIFF_SEED").unwrap_or_else(|_| "1".into()))
        .arg("--history")
        .arg(std::env::var("PV_LAB_DIFF_HISTORY").unwrap_or_else(|_| "4".into()));
    if let Ok(exporter) = std::env::var("PV_LAB_EXPORTER") {
        cmd.arg("--exporter").arg(exporter);
    }
    let out = cmd.output().expect("python3 runs (needed by this test)");
    assert!(
        out.status.success(),
        "differential.py failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (mut replays, mut invisible, mut invisible_differ, mut invisible_after) =
        (0_u64, 0_u64, 0_u64, 0_u64);
    let mut windows = 0_usize;
    // Replays where the exporter reports fewer deliveries after the block
    // than block_window: a leak it would hide.
    let mut under = 0_u64;
    let mut stats: HashMap<String, u64> = HashMap::new();
    let mut mismatches = Vec::new();
    for line in String::from_utf8(out.stdout).expect("utf-8").lines() {
        let r: Record = serde_json::from_str(line).expect("a replay record");
        replays += 1;
        for (k, v) in &r.stats {
            *stats.entry(k.clone()).or_default() += v;
        }
        let probes = probes(&r);
        let oracle: Vec<_> = r
            .windows
            .iter()
            .map(|&(rpc, until)| block_window(&probes, rpc, until))
            .collect();
        windows += oracle.len();
        let after: usize = oracle.iter().map(|w| w.delivered_after_block).sum();
        let after_differs = after != r.exporter_after;
        let mut differ = after_differs;
        let mut detail = format!("after: exporter {} oracle {after}", r.exporter_after);
        if let Some(ew) = &r.exporter_windows {
            let ow: Vec<_> = oracle
                .iter()
                .map(|w| (w.sent, w.delivered, w.delivered_after_block))
                .collect();
            if *ew != ow {
                differ = true;
                detail = format!("{detail}; windows: exporter {ew:?} oracle {ow:?}");
            }
        }
        under += u64::from(r.exporter_after < after);
        if r.invisible {
            invisible += 1;
            invisible_differ += u64::from(differ);
            invisible_after += u64::from(after_differs);
        }
        if differ {
            mismatches.push(format!("replay {}: {detail}", r.replay));
        }
    }

    eprintln!(
        "exporter differential: {replays} replays, {windows} windows; {} mismatches \
         ({under} under-report deliveries after the block); {invisible} replays with a tick \
         the sink cannot place ({invisible_differ} of them differ, {invisible_after} in \
         deliveries after the block); generated: {stats:?}",
        mismatches.len()
    );
    assert!(replays >= 100, "only {replays} replays");
    for feature in ["straddle", "late", "leak", "control_lost", "late_mark"] {
        assert!(
            stats.get(feature).copied().unwrap_or(0) > 0,
            "no replay exercised {feature}"
        );
    }
    assert!(
        mismatches.is_empty(),
        "{} of {replays} replays differ from block_window, e.g.:\n{}",
        mismatches.len(),
        mismatches
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
