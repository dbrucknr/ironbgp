//! The `gr-expiry` phase (pathvectord only, two receivers): blocks made
//! while the daemon handles a Graceful Restart helper event on a full table
//! (#107).
//!
//! Receiver 0 advertises Graceful Restart for IPv4 with a Restart Time of
//! `--gr-restart-time` seconds; receiver 1 does not. Block/unblock pairs
//! start every `--change-interval-ms` (at most `--change-concurrency` in
//! flight) and are judged at receiver 1 only, as in `change-during-dump`.
//! Two seconds in, receiver 0's container is killed: its BIRD sends no
//! NOTIFICATION, so the daemon keeps its routes as stale (RFC 4724 §4.2) and
//! starts the Restart Time. The phase waits for the expiry (the daemon's
//! `gr_deadline` lock-hold count goes up), keeps the changes going for
//! `GR_TAIL` more, then lets them finish. Receiver 1's session must hold
//! throughout and every change must be seen there within `--timeout-secs`.
//! Receiver 0 is then started again and must reach exactly N.
//!
//! Per change: the wall-clock call start (for joining with a capture), its
//! offset from the kill and from the expiry, the API latency and the
//! visibility latency at receiver 1, in `gr-expiry-changes.tsv`. The lock
//! window runs from just before the kill to the end of the changes.

use super::{
    Arc, Args, AtomicBool, ChangeRecord, Duration, DutHandle, Guard, Instant, Monitor,
    OBSERVER_GRACE, Ordering, POLL, Path, Res, RouteWatch, RunDetail, RunMetrics, Verdict, alive,
    change_pair, change_prefix, docker, join_changes, judge_session_held, lock_diff, ms,
    parse_prom, quantile, receiver_container, receivers, record_lock_summary, run_cmd,
    scrape_metrics, secs, sleep, start_receiver, wait_receivers, watch_routes,
};
use std::fmt::Write as _;

/// How long the changes go on after the expiry was seen.
const GR_TAIL: Duration = Duration::from_secs(5);
/// Changes before the kill: the steady-state control.
const GR_LEAD: Duration = Duration::from_secs(2);

/// Lines for receiver `i`'s `protocol bgp dut` when the phase runs: receiver
/// 0 advertises Graceful Restart (BIRD's `on` lists IPv4 in the capability;
/// `aware`, the default, lists no family, so nothing would be retained).
pub(super) fn bird_gr_lines(args: &Args, i: usize) -> String {
    if i == 0 && args.phases.contains(&super::Phase::GrExpiry) {
        format!(
            "  graceful restart on;\n  graceful restart time {};\n",
            args.gr_restart_time
        )
    } else {
        String::new()
    }
}

/// `count{kind=...}` of the state-lock hold histogram.
fn holds_of(text: &str, kind: &str) -> f64 {
    super::prom_value(
        &parse_prom(text),
        "pathvectord_state_lock_hold_seconds_count",
        &[("kind", kind)],
    )
    .unwrap_or(0.0)
}

/// Wall-clock seconds of `t`, given one pairing of the two clocks.
fn wall(t: Instant, (i0, w0): (Instant, f64)) -> f64 {
    if t >= i0 {
        w0 + secs(t - i0)
    } else {
        w0 - secs(i0 - t)
    }
}

fn signed(t: Instant, from: Instant) -> f64 {
    if t >= from {
        secs(t - from)
    } else {
        -secs(from - t)
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::many_single_char_names
)]
pub(super) async fn gr_expiry(
    args: &Args,
    dut: &mut DutHandle,
    mon: &Monitor,
    guard: &Guard,
    pid: u32,
    n: u64,
    dir: &Path,
    m: &mut RunMetrics,
    detail: &mut RunDetail,
) -> Res<()> {
    let DutHandle::Pathvectord { client, .. } = dut else {
        return Err("pathvectord only".into());
    };
    if receivers() != 2 {
        return Err("needs --receivers 2: receiver 1 is the one that stays up".into());
    }
    let client = client.clone();
    let deadline = Duration::from_secs(args.timeout_secs);
    let interval = Duration::from_millis(args.change_interval_ms);
    let clock = (
        Instant::now(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs_f64(),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let w1: Arc<RouteWatch> = Arc::default();
    let observer = tokio::spawn(watch_routes(1, Arc::clone(&w1), Arc::clone(&stop)));
    let t0 = Instant::now();
    let mut records: Vec<ChangeRecord> = Vec::new();
    let mut k = 1_000_000_u32;
    let mut marks: Option<(Instant, Instant)> = None;
    let mut window = None;

    let phase = async {
        while w1.established().is_none() {
            alive(guard, pid)?;
            if let Some(e) = w1.failed() {
                return Err(e);
            }
            if t0.elapsed() > deadline {
                return Err("receiver 1 not seen Established".into());
            }
            sleep(super::PROBE_GAP).await;
        }
        let before = scrape_metrics().await?;
        let expiries0 = holds_of(&before, "gr_deadline");
        let sem = Arc::new(tokio::sync::Semaphore::new(args.change_concurrency.max(1)));
        let mut set = tokio::task::JoinSet::new();
        let mut spawn = |set: &mut tokio::task::JoinSet<_>,
                         permit: tokio::sync::OwnedSemaphorePermit| {
            let fut = change_pair(
                client.clone(),
                vec![Arc::clone(&w1)],
                (0, t0),
                change_prefix(k),
                deadline,
                false,
            );
            k += 1;
            set.spawn(async move {
                let r = fut.await;
                drop(permit);
                r
            });
        };
        let mut t_kill = None;
        let mut t_exp: Option<Instant> = None;
        loop {
            let permit = Arc::clone(&sem).acquire_owned().await.expect("open");
            alive(guard, pid)?;
            if t_kill.is_none() && t0.elapsed() >= GR_LEAD {
                // No NOTIFICATION: the daemon sees the connection close.
                let t = Instant::now();
                run_cmd(
                    docker(&["kill", &receiver_container(0)]),
                    Duration::from_secs(30),
                )
                .await?;
                t_kill = Some(t);
                println!("  gr-expiry: receiver 0 killed");
            }
            if let Some(tk) = t_kill
                && t_exp.is_none()
            {
                if let Ok(text) = scrape_metrics().await
                    && holds_of(&text, "gr_deadline") > expiries0
                {
                    t_exp = Some(Instant::now());
                    println!(
                        "  gr-expiry: Restart Time expiry seen {:.2} s after the kill",
                        secs(tk.elapsed())
                    );
                } else if tk.elapsed()
                    > Duration::from_secs(u64::from(args.gr_restart_time)) + deadline
                {
                    return Err("the Restart Time expiry was never seen".into());
                }
            }
            if t_exp.is_some_and(|t| t.elapsed() >= GR_TAIL) {
                break;
            }
            spawn(&mut set, permit);
            sleep(interval).await;
        }
        join_changes(&mut set, &mut records).await?;
        let after = scrape_metrics().await?;
        window = Some(lock_diff(&before, &after));
        let (tk, te) = (t_kill.expect("killed"), t_exp.expect("seen"));
        marks = Some((tk, te));
        // Receiver 1 kept its one session throughout.
        let to = Instant::now();
        loop {
            match judge_session_held(1, &mon.since(1, t0), t0, to) {
                Verdict::Done(()) => break,
                Verdict::Failed(e) => return Err(e),
                Verdict::Pending if to.elapsed() > OBSERVER_GRACE => {
                    return Err("receiver 1: no reading after the changes".into());
                }
                Verdict::Pending => sleep(POLL).await,
            }
        }
        Ok::<_, String>(())
    }
    .await;
    stop.store(true, Ordering::Relaxed);
    let _ = observer.await;

    // Records, whatever the verdict.
    let mut out = String::from(
        "prefix\top\twall_start\tsecs_after_kill\tsecs_after_expiry\tapi_ms\tvis_r1_ms\n",
    );
    let (tk, te) = marks.unwrap_or((t0, t0));
    for r in &records {
        let _ = writeln!(
            out,
            "{}/32\t{}\t{:.6}\t{:.4}\t{:.4}\t{:.3}\t{:.3}",
            r.prefix,
            if r.block { "block" } else { "unblock" },
            wall(r.start, clock),
            signed(r.start, tk),
            signed(r.start, te),
            ms(r.api),
            r.vis.first().map_or(f64::NAN, |v| ms(*v)),
        );
    }
    let _ = std::fs::write(dir.join("gr-expiry-changes.tsv"), out);
    phase?;

    let h = window.expect("set with the marks");
    record_lock_summary(m, "gr_expiry", &h);
    for kind in ["gr_deadline", "event_batch", "outbound_pump"] {
        if let Some(v) = h
            .get(&("hold".to_string(), kind.to_string()))
            .and_then(|x| x.bound(1.0))
        {
            m.insert(format!("locks.gr_expiry.{kind}_hold_max_s"), v);
        }
    }
    let api = |pred: &dyn Fn(&ChangeRecord) -> bool| -> Vec<f64> {
        records
            .iter()
            .filter(|r| pred(r))
            .map(|r| ms(r.api))
            .collect()
    };
    let vis = |pred: &dyn Fn(&ChangeRecord) -> bool| -> Vec<f64> {
        records
            .iter()
            .filter(|r| pred(r))
            .filter_map(|r| r.vis.first().map(|v| ms(*v)))
            .collect()
    };
    let steady = |r: &ChangeRecord| r.start < tk;
    // From one second before the expiry was seen (it is seen up to a scrape
    // late) to the end.
    let around = |r: &ChangeRecord| signed(r.start, te) >= -1.0;
    for (label, pred) in [
        ("steady", &steady as &dyn Fn(&ChangeRecord) -> bool),
        ("expiry", &around),
    ] {
        let (mut a, mut v) = (api(pred), vis(pred));
        #[allow(clippy::cast_precision_loss)]
        m.insert(format!("gr_expiry.{label}.count"), a.len() as f64);
        for (what, xs) in [("api", &mut a), ("vis_r1", &mut v)] {
            for (q, name) in [(0.5, "p50"), (0.99, "p99"), (1.0, "max")] {
                if let Some(x) = quantile(xs, q) {
                    m.insert(format!("gr_expiry.{label}.{what}_{name}_ms"), x);
                }
            }
        }
    }
    println!(
        "  gr-expiry: {} changes; around the expiry API max {:.1} ms, receiver 1 max {:.1} ms",
        records.len(),
        m.get("gr_expiry.expiry.api_max_ms")
            .copied()
            .unwrap_or(f64::NAN),
        m.get("gr_expiry.expiry.vis_r1_max_ms")
            .copied()
            .unwrap_or(f64::NAN)
    );
    detail.locks.push(("gr-expiry".into(), h));

    // Receiver 0 back, with the whole table.
    let t_back = Instant::now();
    start_receiver(args, 0, dir).await?;
    wait_receivers(mon, guard, &[0], n, t_back, deadline, None, false, pid)
        .await
        .map_err(|e| format!("receiver 0 after the expiry: {e}"))?;
    Ok(())
}
