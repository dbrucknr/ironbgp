//! A small recorded run that passes, then one change of its records for each
//! way a verdict must fail. The recorded values are written here by hand
//! from what each record means; nothing is taken from the judge's output.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::judge::{self, Judged};
use super::plan::{Limits, Params, Plan, SCHEMA};
use super::records as rec;
use super::wire::build;
use crate::verdict::Failure;

/// Seconds of one cycle: load 2, steady 10, burst 4, quiet 4.
const CYCLE: f64 = 20.0;
const CYCLES: usize = 8;
const START: f64 = 1000.0;
const END: f64 = START + CYCLE * 8.0;

fn params() -> Params {
    Params {
        routes: 3,
        duration: CYCLE * 8.0,
        steady: 10.0,
        burst: 4.0,
        quiet: 4.0,
        settle: 2.0,
        rate: 5.0,
        pool: 100,
        urgent: false,
        burst_sizes: vec![2],
        burst_gap: 1.0,
        batch: 10,
        seed: 1,
        sample: 1.0,
        router_read: 10.0,
        probe_rate: 10.0,
        toggle: 2.0,
        in_load: 2,
        load_rate: 0.0,
    }
}

/// The records of a run, as files in a directory of their own.
struct Run {
    dir: PathBuf,
    limits: Limits,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What a test changes before the records are written.
#[derive(Default)]
struct Change {
    /// Milliseconds a change takes: (time asked, whether in a load).
    latency: Option<fn(f64, bool) -> f64>,
    /// Routes of the table that arrive 4 s into each cycle, 2 s after the
    /// load phase: from this one on. Those before it arrive in the phase.
    late_from: Option<usize>,
    /// The whole table is sent again at that time.
    again: bool,
    /// Edits sample `i` (at START - 1 + i).
    sample: Option<fn(usize, &mut Value)>,
    /// Whether a probe to this address at this time is delivered.
    delivered: Option<fn(&str, f64) -> bool>,
    /// More packets at the end of the capture's session.
    packets: Vec<(f64, Vec<u8>)>,
    skip_marks: Option<(f64, f64)>,
    log: &'static str,
}

const LOG: &str = "2026-12-18T20:00:00.000001Z  WARN ironbgpd::m: plaintext address=0.0.0.0\n\
2026-12-18T20:00:01.000001Z  INFO ironbgpd::session: session established peer=198.51.100.1\n";

fn lines(v: &[Value]) -> String {
    v.iter().map(|v| format!("{v}\n")).collect()
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
fn run(name: &str, c: &Change) -> Run {
    let dir = std::env::temp_dir().join(format!("soak-judge-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["logs", "capture", "probes"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let write = |rel: &str, text: &[u8]| std::fs::write(dir.join(rel), text).unwrap();
    // 80 changes in 8 s of load would be needed at this rate: the limit on
    // how few make a p99 is lowered instead, as a short run's plan would.
    let limits = Limits {
        latency_samples: 10,
        ..Limits::agreed(&params())
    };
    let plan = Plan {
        schema: SCHEMA.into(),
        started: START - 5.0,
        params: params(),
        limits: limits.clone(),
        fault: None,
        disk: vec![],
        disk_limit: 1 << 30,
        facts: json!({}),
    };
    write(rec::PLAN, &serde_json::to_vec(&plan).unwrap());

    let (mut phases, mut checkpoints) = (Vec::new(), Vec::new());
    let (mut requests, mut seq) = (Vec::new(), 0u64);
    let mut packets = vec![(START - 3.0, build::tcp(START - 3.0, 0, 2, &[]))];
    let mut at_seq = 1u32;
    let mut send = |packets: &mut Vec<(f64, Vec<u8>)>, t: f64, m: &[u8]| {
        packets.push((t, build::tcp(t, at_seq, 16, m)));
        at_seq += u32::try_from(m.len()).unwrap();
    };
    send(&mut packets, START - 2.9, &build::bgp(1, &[4; 10]));
    let mut ask = |t: f64, set: &str, announce: bool, first: usize, count: usize, version: u16| {
        requests.push(
            json!({"ev": "ask", "seq": seq, "t": t, "set": set, "announce": announce,
            "first": first, "step": 1, "count": count, "version": version}),
        );
        requests.push(json!({"ev": "answer", "seq": seq, "t": t + 0.001, "error": null}));
        seq += 1;
    };
    ask(START - 1.0, "held", true, 0, 1, 1);
    let mut toggles = Vec::new();
    // Per address: when each block takes effect, and its unblock.
    let mut in_load: [Vec<(f64, f64)>; 2] = Default::default();
    for k in 0..CYCLES {
        let t = START + CYCLE * k as f64;
        for (kind, a, b) in [
            ("load", 0.0, 2.0),
            ("steady", 2.0, 12.0),
            ("burst", 12.0, 16.0),
            ("quiet", 16.0, 20.0),
        ] {
            phases.push(json!({"cycle": k, "kind": kind, "start": t + a, "end": t + b}));
        }
        checkpoints.push(
            json!({"label": format!("cycle {k}"), "t": t + 20.0, "settled": 4.0,
            "error": null, "expected": 4, "held": 4, "missing": 0, "extra": 0,
            "wrong_attributes": 0, "examples": [], "originated": 4, "table": null}),
        );
        ask(t, "bulk", true, 0, 3, u16::try_from(k + 1).unwrap());
        // Singles every 0.2 s up to the quiet phase, each with its own
        // address; the load's last route arrives at 1.9 s.
        let mut timed: Vec<(f64, Vec<u8>)> = Vec::new();
        for i in 0..80usize {
            let asked = t + 0.1 + 0.2 * i as f64;
            // Half the pool is announced when the cycles end.
            let announce = (k + i) % 2 == 0;
            ask(asked, "pool", announce, i, 1, 1);
            let took = c
                .latency
                .map_or(if asked < t + 2.0 { 100.0 } else { 10.0 }, |f| {
                    f(asked, asked < t + 2.0)
                });
            let a = Ipv4Addr::new(198, 18, 0, u8::try_from(i).unwrap());
            let m = if announce {
                build::update(&[], &[a])
            } else {
                build::update(&[a], &[])
            };
            timed.push((asked + took / 1000.0, m));
        }
        let bulk: Vec<Ipv4Addr> = (0..3).map(|i| Ipv4Addr::new(100, 64, 0, i)).collect();
        let (early, late) = bulk.split_at(c.late_from.unwrap_or(3));
        timed.push((t + 1.95, build::update(&[], early)));
        if !late.is_empty() {
            timed.push((t + 4.0, build::update(&[], late)));
        }
        if c.again {
            timed.push((t + 4.0, build::update(&[], &bulk)));
        }
        // Four bursts of two routes, a second apart.
        for b in [12.0, 13.0, 14.0, 15.0] {
            ask(t + b, "bulk", false, 0, 2, 0);
            ask(
                t + b + 0.3,
                "bulk",
                true,
                0,
                2,
                u16::try_from(k + 1).unwrap(),
            );
            timed.push((t + b + 0.05, build::update(&bulk[..2], &[])));
            timed.push((t + b + 0.35, build::update(&[], &bulk[..2])));
        }
        timed.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (t, m) in timed {
            send(&mut packets, t, &m);
        }
        // The probe addresses' changes, in the order made, as in a ledger.
        // Two are blocked while the load is being sent: the first load's
        // blocks take 1 s to act, the others' 0.2 s.
        let mut probed = Vec::new();
        for (i, blocks) in in_load.iter_mut().enumerate() {
            let (block, unblock) = (t + 0.55 + 0.5 * i as f64, t + 4.05);
            probed.push((block, "inload", true, i));
            probed.push((unblock, "inload", false, i));
            blocks.push((block + if k == 0 { 1.0 } else { 0.2 }, unblock));
        }
        // One behind the load, and one at rest.
        for (block, unblock) in [(t + 1.9, t + 4.0), (t + 6.0, t + 8.0)] {
            probed.push((block, "toggle", true, 0));
            probed.push((unblock, "toggle", false, 0));
            toggles.push((block, unblock));
        }
        probed.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (t, set, announce, i) in probed {
            ask(t, set, announce, i, 1, u16::from(announce));
        }
    }
    for (label, n, settled) in [("final", 4, 5.0), ("withdrawn", 0, 5.0)] {
        checkpoints.push(json!({"label": label, "t": END + 1.0, "settled": settled,
            "error": null, "expected": n, "held": n, "missing": 0, "extra": 0,
            "wrong_attributes": 0, "examples": [], "originated": n, "table": null}));
    }
    // At the end everything is withdrawn, the pool in one request.
    ask(END + 1.5, "pool", false, 0, 100, 0);
    let odd = |i: &u8| i % 2 == 1;
    let held: Vec<Ipv4Addr> = (0..80)
        .filter(odd)
        .map(|i| Ipv4Addr::new(198, 18, 0, i))
        .collect();
    send(&mut packets, END + 1.6, &build::update(&held, &[]));
    ask(END + 2.0, "held", false, 0, 1, 0);
    write(rec::PHASES, lines(&phases).as_bytes());
    write(rec::CHECKPOINTS, lines(&checkpoints).as_bytes());
    write(rec::REQUESTS, lines(&requests).as_bytes());

    let n = 1 + usize::try_from((END - START) as i64).unwrap() + 2;
    for i in 0..n + 8 {
        let t = START - 3.0 + i as f64 + 0.5;
        if c.skip_marks.is_none_or(|(a, b)| t < a || t > b) {
            packets.push((t, build::mark(t, t - 0.0001)));
        }
    }
    packets.extend(c.packets.clone());
    packets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cap = build::header();
    for (_, p) in packets {
        cap.extend(p);
    }
    write(rec::CAPTURE, &cap);
    write(
        rec::TCPDUMP,
        b"9 packets captured\n9 packets received by filter\n0 packets dropped by kernel\n",
    );

    let samples: Vec<Value> = (0..n)
        .map(|i| {
            let t = START - 1.0 + i as f64;
            let mut s = json!({"t": t, "mono": i as f64,
                "daemon": {"ironbgpd_bgp_session_up": 1.0,
                    "ironbgpd_bgp_sessions_established_total": 1.0,
                    "ironbgpd_bgp_originated_routes": 4.0,
                    "ironbgpd_bgp_adj_rib_out_prefixes": 4.0,
                    "ironbgpd_log_queue_bytes": 0.0,
                    "ironbgpd_bgp_outbound_pending_prefixes": 0.0,
                    "ironbgpd_bgp_outbound_oldest_pending_seconds": 0.0,
                    "ironbgpd_bgp_outbound_walk_prefixes_remaining": 0.0,
                    "ironbgpd_originated_routes_refused_total": 0.0,
                    "ironbgpd_log_lines_dropped_total": 0.0,
                    "ironbgpd_task_failures_total": 0.0},
                "process": {"ironbgp_lab_process_resident_bytes": 100.0 * 1_048_576.0,
                    "ironbgp_lab_process_cpu_seconds_total": 0.1 * i as f64,
                    "ironbgp_lab_process_threads": 20.0,
                    "ironbgp_lab_process_open_fds": 15.0,
                    "ironbgp_lab_process_found": 1.0},
                "state_bytes": 4096, "state_files": ["restart-marker"], "errors": []});
            if let Some(f) = c.sample {
                f(i, &mut s);
            }
            s
        })
        .collect();
    write(rec::SAMPLES, lines(&samples).as_bytes());
    let reads: Vec<Value> = (0..=CYCLES * 2)
        .map(|i| {
            json!({"t": START + 10.0 * i as f64, "error": null, "state": "Established",
                "established_count": 1, "local_port": 179, "remote_port": 40000,
                "uptime_secs": 3 + 10 * i})
        })
        .collect();
    write(rec::ROUTER, lines(&reads).as_bytes());

    let (mut sent, mut recv) = (String::new(), String::new());
    sent.push_str("{\"event\":\"start\",\"t\":995.0}\n");
    recv.push_str("{\"event\":\"start\",\"t\":994.0}\n");
    for i in 0..1800u32 {
        let t = START - 4.0 + f64::from(i) / 10.0;
        for dst in [
            "203.0.113.20",
            "203.0.113.21",
            "203.0.113.10",
            "203.0.113.11",
            "203.0.113.32",
            "203.0.113.33",
        ] {
            sent.push_str(&format!(
                "{{\"event\":\"sent\",\"dst\":\"{dst}\",\"seq\":{i},\"t\":{t}}}\n"
            ));
            let blocked = match dst {
                "203.0.113.20" => (START - 0.9..END + 2.1).contains(&t),
                "203.0.113.10" => toggles
                    .iter()
                    .any(|(a, b)| (a + 0.05..b + 0.05).contains(&t)),
                "203.0.113.32" => in_load[0].iter().any(|(a, b)| (*a..*b).contains(&t)),
                "203.0.113.33" => in_load[1].iter().any(|(a, b)| (*a..*b).contains(&t)),
                _ => false,
            };
            if c.delivered
                .map_or(!blocked, |f| f(dst, t) || (!blocked && !f("none", t)))
            {
                recv.push_str(&format!(
                    "{{\"event\":\"recv\",\"dst\":\"{dst}\",\"seq\":{i},\"t_sent\":{t},\"t\":{}}}\n",
                    t + 0.001
                ));
            }
        }
    }
    sent.push_str(&format!("{{\"event\":\"stop\",\"t\":{}}}\n", END + 17.0));
    recv.push_str(&format!("{{\"event\":\"stop\",\"t\":{}}}\n", END + 18.0));
    write(rec::SENT, sent.as_bytes());
    write(rec::RECV, recv.as_bytes());

    write(rec::LOG, format!("{LOG}{}", c.log).as_bytes());
    write(
        rec::REVIEWED,
        b"WARN\tironbgpd::m\tplaintext\t1\tthe lab's management network\n",
    );
    write(
        rec::PROCESS,
        format!(
            "{{\"t\":990.0,\"event\":\"start\",\"status\":null}}\n{{\"t\":{},\"event\":\"exit\",\"status\":0}}\n",
            END + 9.0
        )
        .as_bytes(),
    );
    write(
        rec::END,
        format!("{{\"from\":{START},\"until\":{END},\"cycles\":{CYCLES},\"stopped\":null}}")
            .as_bytes(),
    );
    Run { dir, limits }
}

/// The verdicts that failed, each once.
fn failed(j: &Judged) -> Vec<&str> {
    let mut v: Vec<&str> = j.failures.iter().filter_map(Failure::assertion).collect();
    v.dedup();
    v
}

fn judged(dir: &Path) -> Judged {
    let j = judge::judge(dir).unwrap();
    // The report can be written whatever was found.
    serde_json::to_vec(&j).unwrap();
    let plan = rec::read_one(dir, rec::PLAN).unwrap();
    let text = judge::render(&plan, &j);
    let want = if j.incomplete {
        "## Result: INCOMPLETE"
    } else if j.passed {
        "## Result: PASS"
    } else {
        "## Result: FAIL"
    };
    assert!(text.contains(want), "{text}");
    j
}

fn fails_only(name: &str, c: &Change, verdict: &str) {
    let r = run(name, c);
    let j = judged(&r.dir);
    assert!(!j.passed);
    assert_eq!(failed(&j), [verdict], "{:#?}", j.failures);
}

/// Edits one record file of a passing run.
fn edited(name: &str, rel: &str, edit: impl Fn(&str) -> String) -> Judged {
    let r = run(name, &Change::default());
    let text = std::fs::read_to_string(r.dir.join(rel)).unwrap();
    let new = edit(&text);
    assert_ne!(text, new, "the edit changed nothing");
    std::fs::write(r.dir.join(rel), new).unwrap();
    judged(&r.dir)
}

#[test]
fn a_clean_run_passes() {
    let r = run("clean", &Change::default());
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
    assert_ne!(r.limits, Limits::agreed(&params()));
    assert!(j.notes.iter().any(|n| n.contains("not the agreed ones")));
    let s = &j.latency[0];
    // At rest: the ones asked for in the steady phase, 10 s at 5 a second in
    // each of 8 cycles, 10 ms each.
    assert_eq!((s.changes, s.lost), (400, 0));
    assert!((s.p99_ms - 10.0).abs() < 0.01, "{s:?}");
    // The marks were stamped 0.1 ms before they were captured.
    assert!((j.latency_error.capture_p50_ms - 0.1).abs() < 0.01);
    assert!((j.cycles[3].steady_cpu.unwrap() - 0.1).abs() < 1e-9);
}

#[test]
fn slow_changes_fail_by_where_they_were() {
    let at_rest = Change {
        latency: Some(|_, load| if load { 100.0 } else { 101.0 }),
        ..Change::default()
    };
    fails_only("slow-rest", &at_rest, judge::LATENCY);
    // 101 ms is within a load's limit, 501 is not.
    let load = Change {
        latency: Some(|_, load| if load { 101.0 } else { 10.0 }),
        ..Change::default()
    };
    let r = run("ok-load", &load);
    assert!(judged(&r.dir).passed);
    let load = Change {
        latency: Some(|_, load| if load { 501.0 } else { 10.0 }),
        ..Change::default()
    };
    fails_only("slow-load", &load, judge::LATENCY);
}

/// The load lasts until the router has the whole table, not until the
/// controller has sent it; a table sent twice does not make it longer.
#[test]
fn a_load_lasts_until_its_last_route_arrives() {
    let latency: Option<fn(f64, bool) -> f64> = Some(|asked, _| {
        if (asked - START) % CYCLE < 3.95 {
            300.0
        } else {
            10.0
        }
    });
    let late = Change {
        latency,
        late_from: Some(2),
        ..Change::default()
    };
    let r = run("late-route", &late);
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
    let again = Change {
        latency,
        again: true,
        ..Change::default()
    };
    fails_only("sent-again", &again, judge::LATENCY);
}

/// A queue that could not be read is not an empty one. Cycle 0's quiet phase
/// is 1016 to 1020, samples 17 to 21; one incomplete sample is no gap in the
/// record, so only this check can tell.
#[test]
fn an_unread_queue_is_not_an_empty_one() {
    fn pending(s: &mut Value, v: Option<f64>) {
        let d = s["daemon"].as_object_mut().unwrap();
        let k = "ironbgpd_bgp_outbound_pending_prefixes";
        match v {
            Some(v) => d[k] = json!(v),
            None => drop(d.remove(k)),
        }
    }
    let backlog = Change {
        sample: Some(|i, s| match i {
            17..=20 => pending(s, Some(5.0)),
            21 => pending(s, None),
            _ => {}
        }),
        ..Change::default()
    };
    fails_only("unread-queue", &backlog, judge::RESOURCES);
    // Read as empty a second earlier: known, and enough.
    let one = Change {
        sample: Some(|i, s| {
            if i == 21 {
                pending(s, None);
            }
        }),
        ..Change::default()
    };
    let r = run("queue-read-before", &one);
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
}

#[test]
fn a_leaked_probe_fails_blocking() {
    let c = Change {
        delivered: Some(|dst, t| dst == "203.0.113.20" && (t - 1100.0).abs() < 0.01),
        ..Change::default()
    };
    fails_only("leak", &c, judge::BLOCKING);
}

#[test]
fn a_control_that_never_arrives_fails_blocking() {
    for dst in ["203.0.113.21", "203.0.113.11"] {
        let j = edited(&format!("no-{dst}"), rec::RECV, |t| {
            t.lines()
                .filter(|l| !l.contains(dst))
                .fold(String::new(), |o, l| o + l + "\n")
        });
        assert_eq!(failed(&j), [judge::BLOCKING]);
    }
}

fn in_a_load(j: &Judged) -> Option<&str> {
    let mut found = j.findings.iter();
    let row = found.find(|f| f.what == "blocked while a load is sent")?;
    Some(&row.measured)
}

/// Reported apart for the first load, which is all new to the router, and
/// without a limit: over 2 s passes.
#[test]
fn blocks_during_a_load_are_timed_and_not_limited() {
    let r = run("in-load", &Change::default());
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
    let said = in_a_load(&j).unwrap();
    assert!(said.contains("first load 2 blocks, median 1"), "{said}");
    assert!(said.contains("later loads 14 blocks, median 2"), "{said}");
    let slow = Change {
        delivered: Some(|dst, t| dst == "203.0.113.32" && (1020.0..1023.5).contains(&t)),
        ..Change::default()
    };
    let r = run("in-load-slow", &slow);
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
    let said = in_a_load(&j).unwrap();
    assert!(
        said.contains("worst 29") || said.contains("worst 30"),
        "{said}"
    );
}

#[test]
fn a_block_during_a_load_that_leaks_or_does_nothing_fails_blocking() {
    let leak = Change {
        delivered: Some(|dst, t| dst == "203.0.113.33" && (t - 1023.0).abs() < 0.01),
        ..Change::default()
    };
    fails_only("in-load-leak", &leak, judge::BLOCKING);
    let nothing = Change {
        delivered: Some(|dst, t| dst == "203.0.113.33" && (1020.0..1025.0).contains(&t)),
        ..Change::default()
    };
    fails_only("in-load-nothing", &nothing, judge::BLOCKING);
}

/// The unblock is made at rest, so it has the limit of 2 s: here it takes 3 s,
/// from 1024.05, while every other address goes on as it should.
#[test]
fn a_slow_unblock_of_a_block_made_during_a_load_fails_blocking() {
    let slow = Change {
        delivered: Some(|dst, t| {
            (1024.1..1027.0).contains(&t)
                && match dst {
                    "203.0.113.20" | "203.0.113.32" => false,
                    "203.0.113.10" => t < 1026.05,
                    _ => true,
                }
        }),
        ..Change::default()
    };
    fails_only("in-load-slow-unblock", &slow, judge::BLOCKING);
}

/// A run from before there were such blocks: no row, and no failure for it.
#[test]
fn a_run_without_blocks_during_a_load_is_judged_without_them() {
    let r = run("no-in-load", &Change::default());
    let path = r.dir.join(rec::PLAN);
    let mut plan: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    plan["params"].as_object_mut().unwrap().remove("in_load");
    std::fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let requests = std::fs::read_to_string(r.dir.join(rec::REQUESTS)).unwrap();
    let seqs: Vec<Value> = requests
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["set"] == "inload")
        .map(|v| v["seq"].clone())
        .collect();
    let gone = |l: &str| {
        let v: Value = serde_json::from_str(l).unwrap();
        v.get("seq")
            .is_some_and(|s| v.get("dst").is_none() && seqs.contains(s))
            || ["203.0.113.32", "203.0.113.33"]
                .iter()
                .any(|a| v["dst"] == *a)
    };
    for rel in [rec::REQUESTS, rec::SENT, rec::RECV] {
        let text = std::fs::read_to_string(r.dir.join(rel)).unwrap();
        let kept = text.lines().filter(|l| !gone(l));
        let kept = kept.fold(String::new(), |o, l| o + l + "\n");
        std::fs::write(r.dir.join(rel), kept).unwrap();
    }
    let j = judged(&r.dir);
    assert!(j.passed, "{:#?}", j.failures);
    assert_eq!(in_a_load(&j), None);
}

/// More changes than `Live` keeps rows for, the first without any effect on
/// traffic: it must still be among what is judged.
#[test]
fn the_first_of_many_toggles_is_judged() {
    const CHANGES: u32 = 10_500;
    let dir = std::env::temp_dir().join(format!("soak-toggles-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("probes")).unwrap();
    let (mut sent, mut recv) = (String::new(), String::new());
    sent.push_str("{\"event\":\"start\",\"t\":0.0}\n");
    recv.push_str("{\"event\":\"start\",\"t\":0.0}\n");
    // A change at each whole second but the first, two probes in between.
    for i in 0..(CHANGES + 8) * 2 {
        let t = 0.25 + f64::from(i) / 2.0;
        let change = i / 2;
        sent.push_str(&format!(
            "{{\"event\":\"sent\",\"dst\":\"203.0.113.10\",\"seq\":{i},\"t\":{t}}}\n"
        ));
        let blocked = change <= CHANGES && change % 2 == 1 && change != 1;
        if !blocked {
            recv.push_str(&format!(
                "{{\"event\":\"recv\",\"dst\":\"203.0.113.10\",\"seq\":{i},\"t_sent\":{t},\"t\":{}}}\n",
                t + 0.001
            ));
        }
    }
    let end = f64::from(CHANGES + 20);
    sent.push_str(&format!("{{\"event\":\"stop\",\"t\":{end}}}\n"));
    recv.push_str(&format!("{{\"event\":\"stop\",\"t\":{}}}\n", end + 10.0));
    std::fs::write(dir.join(rec::SENT), sent).unwrap();
    std::fs::write(dir.join(rec::RECV), recv).unwrap();
    let asks: Vec<rec::Ask> = (1..=CHANGES)
        .map(|k| rec::Ask {
            seq: u64::from(k),
            t: f64::from(k),
            set: rec::Set::Toggle,
            announce: k % 2 == 1,
            first: 0,
            step: 1,
            count: 1,
            version: 1,
        })
        .collect();
    let p = judge::probes(&dir, &asks, 5.0).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(p.rows.len(), CHANGES as usize);
    assert_eq!((p.rows[0].t, p.rows[0].latency), (1.0, None));
    assert_eq!(p.rows.iter().filter(|r| r.latency.is_none()).count(), 1);
}

#[test]
fn memory_growth_fails_memory_and_warm_up_does_not() {
    let grow = Change {
        sample: Some(|i, s| {
            #[allow(clippy::cast_precision_loss)]
            let v = (100.0 + i as f64 * 0.1) * 1_048_576.0;
            s["process"][rec::RSS] = json!(v);
        }),
        ..Change::default()
    };
    // 2 MiB a cycle on 104: over 5 % from the third cycle to the last.
    fails_only("grow", &grow, judge::MEMORY);
    let warm = Change {
        sample: Some(|i, s| {
            if i < 38 {
                s["process"][rec::RSS] = json!(50.0 * 1_048_576.0);
            }
        }),
        ..Change::default()
    };
    let r = run("warm", &warm);
    assert!(judged(&r.dir).passed);
}

#[test]
fn descriptor_growth_a_large_state_directory_and_a_backlog_fail_resources() {
    let fds = Change {
        sample: Some(|i, s| s["process"][rec::FDS] = json!(15 + i / 20)),
        ..Change::default()
    };
    fails_only("fds", &fds, judge::RESOURCES);
    let state = Change {
        sample: Some(|_, s| s["state_bytes"] = json!(1024 * 1024 + 1)),
        ..Change::default()
    };
    fails_only("state", &state, judge::RESOURCES);
    let backlog = Change {
        sample: Some(|_, s| s["daemon"]["ironbgpd_bgp_outbound_pending_prefixes"] = json!(3)),
        ..Change::default()
    };
    fails_only("backlog", &backlog, judge::RESOURCES);
}

/// Shared attribute sets that do not return to their level at rest fail
/// resources; a steady count passes, and a build without the metric is not
/// judged on it.
#[test]
fn shared_sets_that_grow_at_rest_fail_resources() {
    let grow = Change {
        sample: Some(|i, s| s["daemon"][rec::SHARED_SETS] = json!(3 + i / 20)),
        ..Change::default()
    };
    fails_only("sets-grow", &grow, judge::RESOURCES);
    let steady = Change {
        sample: Some(|_, s| s["daemon"][rec::SHARED_SETS] = json!(3)),
        ..Change::default()
    };
    let r = run("sets-steady", &steady);
    assert!(judged(&r.dir).passed);
}

/// Attribute records that grow at rest fail resources, as a record kept after
/// its last route went would; a steady count passes.
#[test]
fn attribute_records_that_grow_at_rest_fail_resources() {
    let grow = Change {
        sample: Some(|i, s| s["daemon"][rec::ATTRIBUTE_RECORDS] = json!(3 + i / 20)),
        ..Change::default()
    };
    fails_only("records-grow", &grow, judge::RESOURCES);
    let steady = Change {
        sample: Some(|_, s| s["daemon"][rec::ATTRIBUTE_RECORDS] = json!(3)),
        ..Change::default()
    };
    let r = run("records-steady", &steady);
    assert!(judged(&r.dir).passed);
}

/// Peer slots that grow at rest fail resources, as a slot never freed
/// after a peer's routes go would; a steady count passes.
#[test]
fn peer_slots_that_grow_at_rest_fail_resources() {
    let grow = Change {
        sample: Some(|i, s| s["daemon"][rec::PEER_SLOTS] = json!(4 + i / 20)),
        ..Change::default()
    };
    fails_only("slots-grow", &grow, judge::RESOURCES);
    let steady = Change {
        sample: Some(|_, s| s["daemon"][rec::PEER_SLOTS] = json!(4)),
        ..Change::default()
    };
    let r = run("slots-steady", &steady);
    assert!(judged(&r.dir).passed);
}

#[test]
fn a_reset_fails_sessions_from_each_side() {
    let daemon = Change {
        sample: Some(|i, s| {
            if i > 50 {
                s["daemon"]["ironbgpd_bgp_sessions_terminated_total"] = json!(1);
            }
        }),
        ..Change::default()
    };
    fails_only("reset-daemon", &daemon, judge::SESSIONS);
    let wire = Change {
        packets: vec![(1100.0, build::tcp(1100.0, 1, 4, &[]))],
        ..Change::default()
    };
    fails_only("reset-wire", &wire, judge::SESSIONS);
    let j = edited("reset-router", rec::ROUTER, |t| {
        t.replace("\"uptime_secs\":103", "\"uptime_secs\":2")
    });
    assert_eq!(failed(&j), [judge::SESSIONS]);
}

#[test]
fn an_unknown_warning_and_lost_lines_fail_logs() {
    let warn = Change {
        log: "2026-12-18T20:00:02.000001Z  WARN ironbgpd: something new x=1\n",
        ..Change::default()
    };
    fails_only("warn", &warn, judge::LOGS);
    let again = Change {
        log: "2026-12-18T20:00:02.000001Z  WARN ironbgpd::m: plaintext address=::\n",
        ..Change::default()
    };
    fails_only("warn-again", &again, judge::LOGS);
    let lost = Change {
        sample: Some(|_, s| s["daemon"]["ironbgpd_log_lines_dropped_total"] = json!(2)),
        ..Change::default()
    };
    fails_only("lost-lines", &lost, judge::LOGS);
}

#[test]
fn a_panic_and_a_second_start_fail_process() {
    let panic = Change {
        sample: Some(|_, s| s["daemon"]["ironbgpd_panics_total"] = json!(1)),
        ..Change::default()
    };
    fails_only("panic", &panic, judge::PROCESS);
    let printed = Change {
        log: "thread 'x' panicked at a.rs:1:1:\n",
        ..Change::default()
    };
    let r = run("panic-text", &printed);
    // The line is also one the log check cannot read.
    assert_eq!(failed(&judged(&r.dir)), [judge::LOGS, judge::PROCESS]);
    let j = edited("restart", rec::PROCESS, |t| {
        format!("{{\"t\":1050.0,\"event\":\"start\",\"status\":null}}\n{t}")
    });
    assert_eq!(failed(&j), [judge::PROCESS]);
    let j = edited("early-exit", rec::PROCESS, |t| t.replace("1169", "1069"));
    assert_eq!(failed(&j), [judge::PROCESS]);
}

#[test]
fn a_gap_in_any_record_fails_monitor() {
    let marks = Change {
        skip_marks: Some((1050.0, 1056.0)),
        ..Change::default()
    };
    fails_only("gap-capture", &marks, judge::MONITOR);
    let samples = Change {
        sample: Some(|i, s| {
            if (50..54).contains(&i) {
                s["errors"] = json!(["timeout"]);
            }
        }),
        ..Change::default()
    };
    fails_only("gap-samples", &samples, judge::MONITOR);
    let clock = Change {
        sample: Some(|i, s| {
            if i >= 50 {
                let t = s["t"].as_f64().unwrap();
                s["t"] = json!(t + 0.05);
            }
        }),
        ..Change::default()
    };
    fails_only("clock", &clock, judge::MONITOR);
    let j = edited("drops", rec::TCPDUMP, |t| {
        t.replace("0 packets dropped by kernel", "7 packets dropped by kernel")
    });
    assert_eq!(failed(&j), [judge::MONITOR]);
    let j = edited("gap-router", rec::ROUTER, |t| {
        t.lines()
            .filter(|l| {
                !["1050", "1060", "1070"]
                    .iter()
                    .any(|x| l.contains(&format!("\"t\":{x}")))
            })
            .fold(String::new(), |o, l| o + l + "\n")
    });
    assert_eq!(failed(&j), [judge::MONITOR]);
}

#[test]
fn a_checkpoint_that_differs_or_is_missing_fails_routes() {
    let j = edited("differs", rec::CHECKPOINTS, |t| {
        t.replacen("\"missing\":0", "\"missing\":1", 1)
    });
    assert_eq!(failed(&j), [judge::ROUTES]);
    let j = edited("no-checkpoint", rec::CHECKPOINTS, |t| {
        t.lines().skip(1).fold(String::new(), |o, l| o + l + "\n")
    });
    assert_eq!(failed(&j), [judge::ROUTES]);
}

#[test]
fn a_run_stopped_early_is_incomplete() {
    let j = edited("stopped", rec::END, |t| t.replace("null", "\"asked to\""));
    assert!(j.incomplete && !j.passed);
    assert_eq!(failed(&j), [judge::COMPLETE]);
    let j = edited("refused", rec::REQUESTS, |t| {
        t.replacen("\"error\":null", "\"error\":\"x\"", 1)
    });
    assert_eq!(failed(&j), [judge::COMPLETE]);
}

/// A request refused with `ABORTED` and then accepted is complete, and the
/// report counts it; one never accepted has an error and is not (#709).
#[test]
fn a_request_sent_again_after_refusals_is_counted_and_complete() {
    let j = edited("resent", rec::REQUESTS, |t| {
        t.replacen("\"error\":null", "\"error\":null,\"refused\":3", 1)
    });
    assert!(j.passed, "{:#?}", j.failures);
    let r = run("resent-text", &Change::default());
    let text = std::fs::read_to_string(r.dir.join(rec::REQUESTS)).unwrap();
    std::fs::write(
        r.dir.join(rec::REQUESTS),
        text.replacen("\"error\":null", "\"error\":null,\"refused\":3", 2),
    )
    .unwrap();
    let plan = rec::read_one(r.dir.as_path(), rec::PLAN).unwrap();
    let report = judge::render(&plan, &judged(&r.dir));
    assert!(
        report.contains("2 refused and sent again (6 refusals, at most 3 for one)"),
        "{report}"
    );
    let j = edited("never-accepted", rec::REQUESTS, |t| {
        t.replacen(
            "\"error\":null",
            "\"error\":\"refused 7 times: busy\",\"refused\":6",
            1,
        )
    });
    assert_eq!(failed(&j), [judge::COMPLETE]);
}

/// The planned workload must have been carried out, part by part. Each case
/// leaves out or changes requests of cycle 2 (from t = 1040), or of all.
#[test]
fn a_workload_not_as_planned_is_not_complete() {
    type Edit = fn(&mut Value) -> bool;
    fn at(v: &Value) -> f64 {
        v["t"].as_f64().unwrap()
    }
    fn bulk(v: &Value) -> bool {
        v["set"] == "bulk"
    }
    let cases: [(&str, &str, Edit); 13] = [
        ("no-bursts", "no burst of 2 routes ran", |v| {
            !(bulk(v) && v["count"] == 2)
        }),
        ("a-burst-phase", "no burst in its last 4.0 s", |v| {
            !(bulk(v) && (1052.0..1056.0).contains(&at(v)))
        }),
        // Bursts at 1052 and 1055 only: the second was due at 1053.
        ("a-late-burst", "2.0 s late", |v| {
            !(bulk(v) && (1053.0..1055.0).contains(&at(v)))
        }),
        ("small-bursts", "is not 2 routes withdrawn", |v| {
            if bulk(v) && v["count"] == 2 {
                v["count"] = json!(1);
            }
            true
        }),
        ("other-routes-back", "is not 2 routes withdrawn", |v| {
            if bulk(v) && v["count"] == 2 && v["announce"] == true {
                v["first"] = json!(1);
            }
            true
        }),
        ("part-of-a-load", "2 of 3 routes announced", |v| {
            if bulk(v) && v["count"] == 3 && at(v) > 1039.0 {
                v["count"] = json!(2);
            }
            true
        }),
        ("an-old-load", "0 of 3 routes announced", |v| {
            if bulk(v) && v["count"] == 3 && at(v) > 1039.0 {
                v["version"] = json!(1);
            }
            true
        }),
        ("no-singles-in-bursts", "0 single changes of 20", |v| {
            !(v["set"] == "pool" && (1052.0..1056.0).contains(&at(v)))
        }),
        ("no-toggles", "0 probe blocks of 1", |v| {
            v["set"] != "toggle"
        }),
        (
            "no-block-behind-the-load",
            "no probe block at its end",
            |v| !(v["set"] == "toggle" && at(v) < 1002.0),
        ),
        (
            "no-block-in-a-load",
            "1 probe blocks of 2 while it was being sent",
            |v| !(v["set"] == "inload" && v["first"] == 1 && at(v) < 1022.0 && at(v) > 1020.0),
        ),
        ("no-block-at-rest", "0 probe blocks of 1", |v| {
            !(v["set"] == "toggle" && (at(v) - 1000.0) % 20.0 > 5.0)
        }),
        ("not-quiet", "1 request(s) in a quiet phase", |v| {
            if v["set"] == "pool" && (1055.8..1056.0).contains(&at(v)) {
                v["t"] = json!(1058.0);
            }
            true
        }),
    ];
    for (name, says, keep) in cases {
        let j = edited(name, rec::REQUESTS, |t| {
            let mut gone = Vec::new();
            let mut out = Vec::new();
            for l in t.lines() {
                let mut v: Value = serde_json::from_str(l).unwrap();
                if v["ev"] == "ask" && !keep(&mut v) {
                    gone.push(v["seq"].clone());
                } else if !gone.contains(&v["seq"]) {
                    out.push(v);
                }
            }
            lines(&out)
        });
        assert!(failed(&j).contains(&judge::COMPLETE), "{name}");
        let text = format!("{:#?}", j.findings);
        assert!(text.contains(says), "{name}: {text}");
    }
}

/// Each timed phase lasts as long as the plan says, whatever the others do.
#[test]
fn a_phase_shorter_than_planned_is_not_complete() {
    for (kind, was) in [("steady", 10.0), ("burst", 4.0), ("quiet", 4.0)] {
        let j = edited(&format!("short-{kind}"), rec::PLAN, |t| {
            let mut v: Value = serde_json::from_str(t).unwrap();
            assert_eq!(v["params"][kind], json!(was));
            v["params"][kind] = json!(was + 1.0);
            v.to_string()
        });
        assert_eq!(failed(&j), [judge::COMPLETE], "{kind}");
        let text = format!("{:#?}", j.findings);
        assert!(text.contains(&format!("lasted {was:.1} s of")), "{text}");
    }
}

/// No record may be absent, or cut short, and the run pass.
#[test]
fn a_missing_or_torn_record_never_passes() {
    for rel in [
        rec::REQUESTS,
        rec::PHASES,
        rec::SAMPLES,
        rec::ROUTER,
        rec::CHECKPOINTS,
        rec::PROCESS,
        rec::LOG,
        rec::CAPTURE,
        rec::TCPDUMP,
        rec::SENT,
        rec::RECV,
        rec::REVIEWED,
        rec::END,
    ] {
        let r = run(
            &format!("absent-{}", rel.replace('/', "-")),
            &Change::default(),
        );
        let path = r.dir.join(rel);
        let whole = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!judged(&r.dir).passed, "{rel} absent");
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert!(!judged(&r.dir).passed, "{rel} torn");
    }
    // With no samples at all, no check that needs them may say it passed.
    let r = run("no-samples", &Change::default());
    std::fs::write(r.dir.join(rec::SAMPLES), "").unwrap();
    let j = judged(&r.dir);
    for (verdict, what) in [
        (judge::SESSIONS, "by ironbgpd"),
        (judge::RESOURCES, "outbound queue"),
        (judge::RESOURCES, "state directory"),
        (judge::RESOURCES, "originations refused"),
        (judge::LOGS, "lost lines"),
        (judge::PROCESS, "panics and lost tasks"),
        (judge::MONITOR, "samples"),
        (judge::MONITOR, "clock"),
    ] {
        let f = j
            .findings
            .iter()
            .find(|f| f.verdict == verdict && f.what == what);
        assert!(f.unwrap().problem.is_some(), "{verdict} {what}");
    }
    let r = run("no-plan", &Change::default());
    std::fs::remove_file(r.dir.join(rec::PLAN)).unwrap();
    assert!(judge::judge(&r.dir).is_err());
}
