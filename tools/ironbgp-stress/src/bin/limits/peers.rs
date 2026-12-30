//! Two receivers on one daemon: whether what the second does delays urgent
//! blocks to the first.
//!
//! Each peer has a queue and a session of its own, but the daemon builds every
//! peer's UPDATEs under one lock. In each round the second receiver is well,
//! then loses its session and is sent the whole table, then loses it again and
//! stops reading during that load. The blocks are timed at the first receiver,
//! which reads all the time and keeps its session.

use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    Options, climb,
    host::Guard,
    ledger::Set,
    receiver::{self, Faults, Reading, Receiver, SessionChange},
    report::Case,
    rig::{RECEIVER_ASN, Rig, Sabotage},
    urgent::Latency,
    wire::{Attributes, Prefix},
};

/// How a run goes.
#[derive(Clone, Copy)]
pub struct Plan {
    pub rounds: u32,
    /// How long the second receiver is well, and how long it does not read, in a
    /// round. It sends KEEPALIVEs meanwhile, so its session holds.
    pub span: Duration,
}

pub const COLUMNS: &[&str] = &[
    "routes",
    "load s",
    "second's reload s",
    "well: blocks",
    "well: p50 ms",
    "well: p99 ms",
    "well: worst ms",
    "reloading: blocks",
    "reloading: p50 ms",
    "reloading: p99 ms",
    "reloading: worst ms",
    "stuck: blocks",
    "stuck: p50 ms",
    "stuck: p99 ms",
    "stuck: worst ms",
    "RSS MiB",
    "peak MiB",
];

/// What a negative control does to the second receiver.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// It acts as if it had not been sent one route.
    LoseAtSecond,
    /// It goes on reading when it is to stop.
    NeverStops,
    /// Its session ends once more than the scenario counts, and it recovers.
    OneMoreEnd,
}

pub async fn run(
    options: &Options,
    guard: &Guard,
    dir: &Path,
    routes: u32,
    plan: Plan,
    sabotage: Sabotage,
    fault: Fault,
) -> Case {
    let mut case = Case {
        name: format!("{} {routes}, two receivers", options.family.label()),
        ..Case::default()
    };
    case.figures.insert("routes", f64::from(routes));
    let address = receiver::loopback(3, 1792);
    let config = receiver::Config {
        address,
        asn: RECEIVER_ASN,
        afi: options.family,
        hold_secs: options.hold_secs,
        receive_buffer: options.receive_buffer,
        faults: Faults {
            lose: (fault == Fault::LoseAtSecond).then(|| Set::Base.prefix(options.family, 1)),
            ..Faults::default()
        },
    };
    let limit = Some(routes + climb::HEADROOM);
    let started = async {
        let second = Arc::new(Receiver::start(config).await?);
        let rig =
            Rig::start_beside(options, guard, dir, limit, None, sabotage, Some(address)).await?;
        Ok::<_, String>((second, rig))
    };
    let (second, mut rig) = match started.await {
        Ok(started) => started,
        Err(e) => {
            case.error = Some(e);
            return case;
        }
    };
    let mut second = Second {
        receiver: second,
        ends: 0,
        fault,
    };
    let run = phases(&mut rig, &mut second, &mut case, routes, plan, sabotage).await;
    climb::finish(&mut rig, &mut case, run).await;
    case
}

struct Second {
    receiver: Arc<Receiver>,
    /// Sessions the scenario has ended.
    ends: usize,
    fault: Fault,
}

impl Second {
    /// Waits until `ok`; fails at the settling time, or once the daemon is gone.
    async fn wait(
        &self,
        rig: &mut Rig<'_>,
        what: &str,
        mut ok: impl FnMut(&receiver::State) -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + rig.options.settle();
        while Instant::now() < deadline {
            rig.alive()?;
            let slice = deadline.min(Instant::now() + Duration::from_millis(250));
            if self.receiver.until(slice, &mut ok).await {
                return Ok(());
            }
        }
        Err(format!("the second receiver: not {what} in time"))
    }

    /// Ends its session, and returns when the next was established.
    async fn reconnect(&mut self, rig: &mut Rig<'_>) -> Result<Instant, String> {
        self.receiver.reset();
        self.ends += 1;
        let ends = self.ends;
        let up = |s: &receiver::State| {
            let mut ups = s
                .sessions
                .iter()
                .filter(|e| e.change == SessionChange::Established);
            ups.nth(ends).map(|e| e.at)
        };
        self.wait(rig, "connected again", |s| up(s).is_some())
            .await?;
        Ok(up(&self.receiver.state()).expect("just seen"))
    }

    /// Waits until it holds the base table, and returns when it did.
    async fn full(&self, rig: &mut Rig<'_>, routes: usize) -> Result<Instant, String> {
        self.wait(rig, "sent the table", |s| s.table.len() >= routes)
            .await?;
        Ok(Instant::now())
    }

    fn held(&self) -> usize {
        self.receiver.state().table.len()
    }
}

/// A receiver's table, and the attributes its routes' indices stand for.
type Snapshot = (HashMap<Prefix, u16>, Vec<Attributes>);

/// A copy, to compare without the receiver's lock: it needs that for its
/// KEEPALIVEs, and comparing millions of routes can outlast the Hold Time.
fn snapshot(r: &Receiver) -> Snapshot {
    let state = r.state();
    (state.table.clone(), state.attributes().cloned().collect())
}

/// Whether both hold the same routes with the same attributes. The two number
/// their attributes each in its own order.
fn same((a, a_sets): &Snapshot, (b, b_sets): &Snapshot) -> bool {
    a.len() == b.len()
        && a.iter().all(|(p, &i)| {
            b.get(p)
                .is_some_and(|&j| a_sets[usize::from(i)] == b_sets[usize::from(j)])
        })
}

async fn phases(
    rig: &mut Rig<'_>,
    second: &mut Second,
    case: &mut Case,
    routes: u32,
    plan: Plan,
    sabotage: Sabotage,
) -> Result<(), String> {
    let o = rig.options;
    // One route short with that fault: it is not what this waits for.
    let all = routes as usize - usize::from(second.fault == Fault::LoseAtSecond);
    second
        .wait(rig, "connected", |s| !s.sessions.is_empty())
        .await?;

    rig.stop_urgent().await;
    rig.mark();
    let t0 = Instant::now();
    rig.send(Set::Base, 0..routes, Some(0)).await;
    let loaded = rig.settle("load", t0).await?;
    second.full(rig, all).await?;
    let took = |to: Option<Instant>| to.map_or(f64::NAN, |t| (t - t0).as_secs_f64());
    case.figures.insert("load s", took(loaded));

    let (mut well, mut reloading, mut stuck) = (vec![], vec![], vec![]);
    let mut reload = 0.0_f64;
    let mut read_on = Vec::new();
    rig.start_urgent(sabotage.hold_back)?;
    for _ in 0..plan.rounds {
        let t = Instant::now();
        tokio::time::sleep(plan.span).await;
        well.push((t, Instant::now()));

        let up = second.reconnect(rig).await?;
        let full = second.full(rig, all).await?;
        reloading.push((up, full));
        reload = reload.max((full - up).as_secs_f64());
        tokio::time::sleep(Duration::from_secs(1)).await;

        // It stops as soon as the session is up, with the table under way.
        let up = second.reconnect(rig).await?;
        if second.fault != Fault::NeverStops {
            second.receiver.read(Reading::Stopped { keepalives: true });
        }
        tokio::time::sleep_until((up + plan.span).into()).await;
        stuck.push((up, Instant::now()));
        read_on.push(second.held());
        rig.alive()?;
        second.receiver.read(Reading::Full);
        second.full(rig, all).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if second.fault == Fault::OneMoreEnd {
        second.reconnect(rig).await?;
        second.ends -= 1;
        second.full(rig, all).await?;
    }
    rig.stop_urgent().await;
    rig.settle("end", Instant::now()).await?;

    let most = read_on.iter().max().copied().unwrap_or(0);
    rig.check(
        "second-stuck",
        "stuck",
        most < all,
        format!("it held at most {most} of {all} routes when it read again"),
    );
    let ends = second.receiver.state().ends();
    rig.check(
        "second-session",
        "end",
        ends.len() == second.ends,
        format!(
            "{} sessions ended, {} by the scenario",
            ends.len(),
            second.ends
        ),
    );
    // The first receiver's table has been judged by the client's record.
    let same = same(&snapshot(&second.receiver), &snapshot(&rig.receiver));
    let detail = format!(
        "{} routes at the second receiver, {} at the first{}",
        second.held(),
        rig.held,
        if same { ", all the same" } else { "" }
    );
    rig.check("second-table", "end", same, detail);

    judge(rig, case, "second well", &well, o.rest_limit_ms, WELL);
    judge(
        rig,
        case,
        "second reloading",
        &reloading,
        o.load_limit_ms,
        RELOADING,
    );
    judge(rig, case, "second stuck", &stuck, o.load_limit_ms, STUCK);
    case.figures.insert("second's reload s", reload);
    case.figures
        .insert("RSS MiB", rig.daemon.rss_mib().unwrap_or(f64::NAN));
    Ok(())
}

type Names = [&'static str; 4];
const WELL: Names = [
    "well: blocks",
    "well: p50 ms",
    "well: p99 ms",
    "well: worst ms",
];
const RELOADING: Names = [
    "reloading: blocks",
    "reloading: p50 ms",
    "reloading: p99 ms",
    "reloading: worst ms",
];
const STUCK: Names = [
    "stuck: blocks",
    "stuck: p50 ms",
    "stuck: p99 ms",
    "stuck: worst ms",
];

/// Judges the blocks due in `spans`, one for each round, together.
fn judge(
    rig: &mut Rig<'_>,
    case: &mut Case,
    phase: &str,
    spans: &[(Instant, Instant)],
    limit_ms: f64,
    names: Names,
) {
    let l: Latency = rig.latency_over(spans);
    #[allow(clippy::cast_precision_loss)]
    let figures = [l.count as f64, l.p50, l.p99, l.max];
    case.figures.extend(names.into_iter().zip(figures));
    let pass = l.count > 0 && l.in_outage == 0 && l.p99 <= limit_ms;
    rig.check(
        "block-latency",
        phase,
        pass,
        format!(
            "{} blocks in {} rounds, p50 {:.2} ms, p99 {:.2} ms, worst {:.2} ms; the client was up \
             to {:.2} ms late (p99 limit {limit_ms} ms)",
            l.count,
            spans.len(),
            l.p50,
            l.p99,
            l.max,
            l.client_late
        ),
    );
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;
    use crate::wire::Attribute;

    /// `MULTI_EXIT_DISC` (RFC 4271 §5.1.4).
    fn med(value: u8) -> Attributes {
        vec![Attribute {
            flags: 0x80,
            code: 4,
            value: vec![0, 0, 0, value],
        }]
    }

    #[test]
    fn tables_are_the_same_by_attributes_not_by_their_numbers() {
        let [one, two, three] = [0, 1, 2].map(|i| (IpAddr::from([198, 51, 100, i]), 32));
        let (low, high) = (med(1), med(2));
        let table = (
            HashMap::from([(one, 0), (two, 1)]),
            vec![low.clone(), high.clone()],
        );
        let renumbered = (HashMap::from([(one, 1), (two, 0)]), vec![high, low]);
        assert!(same(&table, &renumbered));
        let swapped = (HashMap::from([(one, 0), (two, 1)]), renumbered.1.clone());
        assert!(!same(&table, &swapped), "other attributes");
        let short = (HashMap::from([(one, 0)]), table.1.clone());
        assert!(
            !same(&table, &short) && !same(&short, &table),
            "one route short"
        );
        let other = (HashMap::from([(one, 0), (three, 1)]), table.1.clone());
        assert!(!same(&table, &other), "another route");
    }
}
