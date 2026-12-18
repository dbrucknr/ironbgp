//! The ceiling: one table size after another until something gives.
//!
//! Each step starts a daemon with no routes and takes it through a controller's
//! day in small: load the table over a session that is already up, replace
//! routes, withdraw some, lose the session and send it all again, run into the
//! route limit, and withdraw everything. Urgent blocks are made throughout.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    Options,
    host::Guard,
    ledger::{Outcome, Set},
    report::Case,
    rig::{Rig, Sabotage},
};

/// How far above the step's size the route limit is set: room for the urgent
/// blocks, and for a request that fits exactly.
const HEADROOM: u32 = 8_000;
/// Blocks at rest are judged over this long.
pub const REST: Duration = Duration::from_secs(3);

pub const COLUMNS: &[&str] = &[
    "routes",
    "load s",
    "load CPU s",
    "RSS MiB",
    "octets per route",
    "reload s",
    "withdraw s",
    "RSS after MiB",
    "peak MiB",
    "harness RSS MiB",
    "least free MiB",
    "receiver busy %",
    "block p99 load ms",
    "block p99 rest ms",
    "block p99 reload ms",
    "held at end",
];

pub async fn step(
    options: &Options,
    guard: &Guard,
    dir: &Path,
    routes: u32,
    sabotage: Sabotage,
) -> Case {
    let mut case = Case {
        name: format!("{} {routes}", options.family.label()),
        ..Case::default()
    };
    case.figures.insert("routes", f64::from(routes));
    let limit = Some(routes + HEADROOM);
    let rig = Rig::start(options, guard, dir, limit, None, sabotage).await;
    let mut rig = match rig {
        Ok(rig) => rig,
        Err(e) => {
            case.error = Some(e);
            return case;
        }
    };
    let run = phases(&mut rig, &mut case, routes, sabotage).await;
    if sabotage.log_error {
        rig.daemon.plant_error();
    }
    finish(&mut rig, &mut case, run).await;
    case
}

/// Closes a case: the last figures, and the blame if it failed.
pub async fn finish(rig: &mut Rig<'_>, case: &mut Case, run: Result<(), String>) {
    rig.abandon_urgent().await;
    case.error = run.err();
    rig.judge_log();
    case.checks = std::mem::take(&mut rig.checks);
    let f = &mut case.figures;
    if let Some(peak) = rig.daemon.peak_mib() {
        f.insert("peak MiB", peak);
    }
    if let Some(rss) = crate::host::proc_status_kib(std::process::id(), "VmHWM:") {
        f.insert("harness RSS MiB", mib(rss));
    }
    f.insert("least free MiB", mib(rig.least_free_kib()));
    #[allow(clippy::cast_precision_loss)]
    f.insert("held at end", rig.held as f64);
    if !case.passed() {
        case.blame = Some(rig.blame());
    }
}

#[allow(clippy::cast_precision_loss)]
fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

fn secs(from: Instant, to: Option<Instant>) -> f64 {
    to.map_or(f64::NAN, |t| {
        t.saturating_duration_since(from).as_secs_f64()
    })
}

async fn phases(
    rig: &mut Rig<'_>,
    case: &mut Case,
    routes: u32,
    sabotage: Sabotage,
) -> Result<(), String> {
    let o = rig.options;
    let idle = rig.daemon.rss_mib().unwrap_or(f64::NAN);

    // Load, on the session that is already up.
    rig.mark();
    let (t0, cpu0) = (Instant::now(), rig.daemon.cpu_secs());
    rig.send(Set::Base, 0..routes, Some(0)).await;
    let (loaded, end) = rig.until_about(Some(routes), t0).await?;
    let busy = rig.receiver_load();
    rig.stop_urgent().await;
    rig.settle("load", t0).await?;
    let l = rig.judge_latency("load", (t0, end), Some(o.load_limit_ms));
    let rss = rig.daemon.rss_mib().unwrap_or(f64::NAN);
    let f = &mut case.figures;
    f.insert("load s", secs(t0, loaded));
    f.insert("load CPU s", rig.daemon.cpu_secs() - cpu0);
    f.insert("receiver busy %", busy * 100.0);
    f.insert("block p99 load ms", l.p99);
    f.insert("RSS MiB", rss);
    f.insert(
        "octets per route",
        (rss - idle) * 1_048_576.0 / f64::from(routes),
    );

    // At rest, with the table full.
    rig.start_urgent(None)?;
    rig.mark();
    let t = Instant::now();
    tokio::time::sleep(REST).await;
    rig.stop_urgent().await;
    let l = rig.judge_latency("rest", (t, t + REST), Some(o.rest_limit_ms));
    case.figures.insert("block p99 rest ms", l.p99);

    // Replace some routes' attributes, then withdraw them.
    let changed = changes(o, routes);
    let some = 0..changed;
    rig.mark();
    let t = Instant::now();
    rig.send(Set::Base, some.clone(), Some(1)).await;
    rig.settle("change", t).await?;
    let t = Instant::now();
    rig.send(Set::Base, some, None).await;
    rig.settle("withdraw some", t).await?;

    // Lose the session: the whole table goes again.
    rig.start_urgent(None)?;
    rig.mark();
    let sessions = rig.sessions_established();
    rig.ends_allowed += 1;
    rig.receiver.reset();
    let up = rig.established(sessions).await?;
    // Urgent blocks go on until the table is back, or the time is up.
    let (full, end) = rig.until_about(Some(routes - changed), up).await?;
    rig.stop_urgent().await;
    rig.settle("reload", up).await?;
    let l = rig.judge_latency("reload", (up, end), Some(o.load_limit_ms));
    let f = &mut case.figures;
    f.insert("reload s", secs(up, full));
    f.insert("block p99 reload ms", l.p99);

    at_the_limit(rig, routes, sabotage).await?;

    // Everything goes.
    rig.mark();
    let t = Instant::now();
    rig.send(Set::Base, 0..routes, None).await;
    let gone = rig.settle("withdraw all", t).await?;
    tokio::time::sleep(REST).await;
    let f = &mut case.figures;
    f.insert("withdraw s", secs(t, gone));
    f.insert("RSS after MiB", rig.daemon.rss_mib().unwrap_or(f64::NAN));
    Ok(())
}

/// How many routes a step replaces and then withdraws: no more than half, so
/// that there is a table left to lose the session with.
fn changes(o: &Options, routes: u32) -> u32 {
    o.changes.min(routes / 2)
}

/// Past the limit a request is refused whole, and every route already held
/// stays (ADR-093). `rig` holds `routes` less those the step withdrew, and the
/// limit is `routes + HEADROOM`.
async fn at_the_limit(rig: &mut Rig<'_>, routes: u32, sabotage: Sabotage) -> Result<(), String> {
    let o = rig.options;
    assert!(o.batch > HEADROOM, "--batch must be over {HEADROOM}");
    let refused = |rig: &Rig| {
        rig.last_outcomes()
            .all(|o| matches!(o, Outcome::Refused(_)))
    };
    let applied = |rig: &Rig| rig.last_outcomes().all(|o| *o == Outcome::Applied);

    // As many as the step withdrew, so that there is room for `HEADROOM` more.
    let held = changes(o, routes);
    rig.mark();
    rig.send(Set::Burst, 0..held, Some(2)).await;
    let t = Instant::now();
    // One route more than that, in one request.
    let over = held..held + HEADROOM + 1;
    rig.send(Set::Burst, over.clone(), Some(3)).await;
    let pass = refused(rig);
    if sabotage.hide_refusals {
        rig.hide_refusals();
    }
    rig.check(
        "limit",
        "one over",
        pass,
        "a request one route past the limit is refused".into(),
    );
    rig.settle("one over", t).await?;

    // Exactly what fits.
    let t = Instant::now();
    rig.send(Set::Burst, over.start..over.end - 1, Some(3))
        .await;
    let pass = applied(rig);
    rig.check(
        "limit",
        "filled",
        pass,
        "a request that reaches the limit exactly is accepted".into(),
    );
    // Full: a new route is refused, a held one can still be changed.
    rig.send(Set::Burst, over.end - 1..over.end, Some(3)).await;
    let full = refused(rig);
    rig.send(Set::Burst, 0..1, Some(4)).await;
    let change = applied(rig);
    rig.check(
        "limit",
        "full",
        full && change,
        "at the limit a new route is refused and a held one can be changed".into(),
    );
    rig.settle("full", t).await?;
    rig.judge_refusals("full").await?;

    let t = Instant::now();
    rig.send(Set::Burst, 0..over.end - 1, None).await;
    rig.settle("below the limit again", t).await?;
    Ok(())
}

/// No route limit, and a memory cap on the daemon alone: what happens when it
/// runs out. There is nothing to pass here but the harness's own account of
/// it: the case reports what it saw.
pub async fn exhaust(options: &Options, guard: &Guard, dir: &Path, cap_mib: u32) -> Case {
    let mut case = Case {
        name: format!("{} no limit, {cap_mib} MiB", options.family.label()),
        ..Case::default()
    };
    let rig = Rig::start(
        options,
        guard,
        dir,
        None,
        Some(cap_mib),
        Sabotage::default(),
    )
    .await;
    let mut rig = match rig {
        Ok(rig) => rig,
        Err(e) => {
            case.error = Some(e);
            return case;
        }
    };
    rig.stop_urgent().await;
    let mut applied = 0;
    let t0 = Instant::now();
    let mut last = Instant::now();
    let mut held = 0;
    while applied < options.exhaust_max && rig.alive().is_ok() {
        let to = applied + options.batch;
        rig.send(Set::Base, applied..to, Some(0)).await;
        let ok = rig.last_outcomes().all(|o| *o == Outcome::Applied);
        if !ok {
            let why = rig
                .last_outcomes()
                .map(|o| format!("{o:?}"))
                .next()
                .unwrap_or_default();
            case.notes.push(format!("the client was told: {why}"));
            break;
        }
        applied = to;
        last = Instant::now();
        held = held.max(rig.receiver.state().table.len());
    }
    // The end may come a moment after the client's error.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let end = match rig.daemon.exit() {
        Some(how) => format!("ironbgpd exited ({how})"),
        None => "ironbgpd was still running".into(),
    };
    case.notes.push(format!(
        "{end} after {applied} routes were accepted in {:.1} s",
        (last - t0).as_secs_f64()
    ));
    {
        let s = rig.receiver.state();
        case.notes.push(format!(
            "the receiver held at least {held} routes before, {} after; sessions ended: {:?}",
            s.table.len(),
            s.ends()
        ));
    }
    case.figures.insert("routes", f64::from(applied));
    case
}
