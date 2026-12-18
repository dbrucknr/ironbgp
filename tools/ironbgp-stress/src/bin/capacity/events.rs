//! The `gr-expiry` phase (ironbgpd only, two receivers): blocks made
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
    Arc, Args, AtomicBool, ChangeRecord, DumpClass, Duration, DutHandle, Guard, Instant, Monitor,
    OBSERVER_GRACE, Ordering, POLL, Path, Res, RouteWatch, RunDetail, RunMetrics, Verdict, alive,
    change_pair, change_prefix, docker, join_changes, judge_session_held, lock_diff, ms,
    parse_prom, quantile, receiver_container, receivers, record_lock_summary, run_cmd,
    scrape_metrics, secs, sleep, start_receiver, wait_receivers, watch_routes,
};
use ironbgp_client::IronbgpClient;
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
        "ironbgpd_state_lock_hold_seconds_count",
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
    let DutHandle::Ironbgpd { client, .. } = dut else {
        return Err("ironbgpd only".into());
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
    // Receiver 0's log goes with its container, which this phase kills.
    detail.sessions.read(&[0]).await?;
    let t0 = Instant::now();
    detail.sessions.open("gr-expiry", &[1], t0);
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
                super::ChangeApi::Ironbgpd(client.clone()),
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
    let read = detail.sessions.read(&[1]).await;
    detail.sessions.classify(&mut records, 1);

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
    read?;
    detail.sessions.close();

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
    let steady = |r: &ChangeRecord| r.class != DumpClass::Outage && r.start < tk;
    // From one second before the Restart Time ran out (the kill plus
    // `--gr-restart-time`; the expiry is seen only once its hold is over) to
    // the end.
    let due = f64::from(args.gr_restart_time) - 1.0;
    let around = |r: &ChangeRecord| r.class != DumpClass::Outage && signed(r.start, tk) >= due;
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

/// Initial `WatchRoutes` snapshots taken during the `watch-during-changes`
/// phase, one after another.
const WATCHES: u32 = 3;

/// A task aborted when this is dropped: a phase that ends early, by error or
/// deadline, does not leave its reader running.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `count` `WatchRoutes` snapshots read to `EndInitial`, the first after
/// `lead`, one second apart: each one's start, end and number of routes.
///
/// Opening each watch and reading its snapshot must end by `until`. Past it
/// the call is dropped, which cancels it, and the reader fails: a daemon
/// that stalls before `EndInitial` cannot hold the phase beyond
/// `--timeout-secs`.
async fn read_watch_snapshots(
    mut client: IronbgpClient,
    count: u32,
    lead: Duration,
    until: Instant,
) -> Result<Vec<(Instant, Instant, u64)>, String> {
    use ironbgp_client::{DaemonClient as _, types::RouteEvent};
    use tokio_stream::StreamExt as _;
    let until = tokio::time::Instant::from_std(until);
    sleep(lead).await;
    let mut spans = Vec::new();
    for j in 0..count {
        let t = Instant::now();
        let snapshot = async {
            let mut stream = client
                .watch_routes(None)
                .await
                .map_err(|e| format!("WatchRoutes: {e}"))?;
            let mut current = 0_u64;
            loop {
                match stream.next().await {
                    Some(Ok(RouteEvent::Current(_))) => current += 1,
                    Some(Ok(RouteEvent::EndInitial)) => return Ok(current),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(format!("WatchRoutes: {e}")),
                    None => return Err("WatchRoutes ended before EndInitial".to_string()),
                }
            }
        };
        let current = tokio::time::timeout_at(until, snapshot)
            .await
            .map_err(|_| format!("watch {j}: no EndInitial by the phase's deadline"))??;
        spans.push((t, Instant::now(), current));
        if j + 1 < count {
            sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(spans)
}

/// The `watch-during-changes` phase (ironbgpd only): block/unblock pairs
/// as in `gr-expiry`, judged at every receiver, while a client opens
/// `WatchRoutes` and reads its initial snapshot of the full table
/// (`WATCHES` times, one after another). Before #107 the daemon walked a
/// clone of the RIB for that snapshot, so the first write meanwhile copied
/// the whole RIB under the write lock. A change is "during" if it started
/// while a snapshot was being read. Records go to `watch-changes.tsv`.
#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::many_single_char_names
)]
pub(super) async fn watch_during_changes(
    args: &Args,
    dut: &mut DutHandle,
    guard: &Guard,
    pid: u32,
    n: u64,
    dir: &Path,
    m: &mut RunMetrics,
    detail: &mut RunDetail,
) -> Res<()> {
    let DutHandle::Ironbgpd { client, .. } = dut else {
        return Err("ironbgpd only".into());
    };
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
    let watches: Vec<Arc<RouteWatch>> = super::all_receivers()
        .iter()
        .map(|_| Arc::default())
        .collect();
    let observers: Vec<_> = super::all_receivers()
        .into_iter()
        .map(|i| tokio::spawn(watch_routes(i, Arc::clone(&watches[i]), Arc::clone(&stop))))
        .collect();
    let t0 = Instant::now();
    detail
        .sessions
        .open("watch-during-changes", &super::all_receivers(), t0);
    let mut records: Vec<ChangeRecord> = Vec::new();
    let mut spans: Vec<(Instant, Instant, u64)> = Vec::new();
    let mut window = None;
    let mut k = 2_000_000_u32;

    let phase = async {
        while !watches.iter().all(|w| w.established().is_some()) {
            alive(guard, pid)?;
            if let Some(e) = watches.iter().find_map(|w| w.failed()) {
                return Err(e);
            }
            if t0.elapsed() > deadline {
                return Err("receivers not seen Established".into());
            }
            sleep(super::PROBE_GAP).await;
        }
        let before = scrape_metrics().await?;
        let sem = Arc::new(tokio::sync::Semaphore::new(args.change_concurrency.max(1)));
        let mut set = tokio::task::JoinSet::new();
        // The snapshots, read by a client of their own, while the changes
        // run. Bounded by the phase's deadline, and stopped if the phase
        // ends first.
        let mut reader = AbortOnDrop(tokio::spawn(read_watch_snapshots(
            client.clone(),
            WATCHES,
            GR_LEAD,
            t0 + deadline,
        )));
        loop {
            let permit = Arc::clone(&sem).acquire_owned().await.expect("open");
            alive(guard, pid)?;
            if reader.0.is_finished() {
                break;
            }
            let fut = change_pair(
                super::ChangeApi::Ironbgpd(client.clone()),
                watches.clone(),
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
            sleep(interval).await;
        }
        spans = (&mut reader.0).await.map_err(|e| e.to_string())??;
        join_changes(&mut set, &mut records).await?;
        let after = scrape_metrics().await?;
        window = Some(lock_diff(&before, &after));
        Ok::<_, String>(())
    }
    .await;
    stop.store(true, Ordering::Relaxed);
    for o in observers {
        let _ = o.await;
    }
    let read = detail.sessions.read(&super::all_receivers()).await;
    detail.sessions.classify(&mut records, 0);

    let during = |t: Instant| spans.iter().any(|&(s, e, _)| t >= s && t <= e);
    let mut out = String::from("prefix\top\twall_start\tduring_watch\tapi_ms");
    for i in super::all_receivers() {
        let _ = write!(out, "\tvis_r{i}_ms");
    }
    out.push('\n');
    for r in &records {
        let _ = write!(
            out,
            "{}/32\t{}\t{:.6}\t{}\t{:.3}",
            r.prefix,
            if r.block { "block" } else { "unblock" },
            wall(r.start, clock),
            u8::from(during(r.start)),
            ms(r.api),
        );
        for v in &r.vis {
            let _ = write!(out, "\t{:.3}", ms(*v));
        }
        out.push('\n');
    }
    for (s, e, c) in &spans {
        let _ = writeln!(
            out,
            "# watch {:.6} .. {:.6} ({:.3} s, {c} routes)",
            wall(*s, clock),
            wall(*e, clock),
            secs(*e - *s)
        );
    }
    let _ = std::fs::write(dir.join("watch-changes.tsv"), out);
    phase?;
    read?;
    detail.sessions.close();
    for (j, (s, e, c)) in spans.iter().enumerate() {
        if *c < n {
            return Err(format!(
                "watch {j}: {c} routes in the snapshot, fewer than {n}"
            ));
        }
        m.insert(format!("watch.snapshot{j}.secs"), secs(*e - *s));
    }

    let h = window.expect("set when the phase passed");
    record_lock_summary(m, "watch", &h);
    for kind in ["grpc_originate", "grpc_withdraw", "grpc_read"] {
        if let Some(v) = h
            .get(&("hold".to_string(), kind.to_string()))
            .and_then(|x| x.bound(1.0))
        {
            m.insert(format!("locks.watch.{kind}_hold_max_s"), v);
        }
    }
    for (label, want) in [("during", true), ("outside", false)] {
        let sel: Vec<&ChangeRecord> = records
            .iter()
            .filter(|r| r.class != DumpClass::Outage && during(r.start) == want)
            .collect();
        let mut a: Vec<f64> = sel.iter().map(|r| ms(r.api)).collect();
        let mut v: Vec<f64> = sel
            .iter()
            .filter_map(|r| r.vis.iter().max().map(|d| ms(*d)))
            .collect();
        #[allow(clippy::cast_precision_loss)]
        m.insert(format!("watch.{label}.count"), a.len() as f64);
        for (what, xs) in [("api", &mut a), ("vis", &mut v)] {
            for (q, name) in [(0.5, "p50"), (0.99, "p99"), (1.0, "max")] {
                if let Some(x) = quantile(xs, q) {
                    m.insert(format!("watch.{label}.{what}_{name}_ms"), x);
                }
            }
        }
    }
    println!(
        "  watch-during-changes: {} changes, {} during a snapshot; during: API max {:.1} ms, \
         every receiver max {:.1} ms",
        records.len(),
        m.get("watch.during.count").copied().unwrap_or(0.0),
        m.get("watch.during.api_max_ms")
            .copied()
            .unwrap_or(f64::NAN),
        m.get("watch.during.vis_max_ms")
            .copied()
            .unwrap_or(f64::NAN),
    );
    detail.locks.push(("watch-during-changes".into(), h));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that accepts `WatchRoutes` and never sends `EndInitial` fails
    /// the reader at its deadline instead of holding it forever.
    #[tokio::test]
    async fn a_watch_that_never_ends_its_snapshot_fails_at_the_deadline() {
        let addr = ironbgp_client::test_server::spawn_quiet_watch_server().await;
        let client = IronbgpClient::connect(format!("http://{addr}")).unwrap();
        let started = Instant::now();
        let until = started + Duration::from_millis(500);

        let read = tokio::time::timeout(
            Duration::from_secs(10),
            read_watch_snapshots(client, 3, Duration::ZERO, until),
        )
        .await
        .expect("the reader outlived its deadline");

        let err = read.expect_err("a snapshot without EndInitial");
        assert!(err.contains("no EndInitial"), "{err}");
        assert!(started.elapsed() >= Duration::from_millis(500));
    }
}
