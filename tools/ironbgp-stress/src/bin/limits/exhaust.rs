//! `limits exhaust`: no route limit, and a memory cap on the daemon alone.
//!
//! What ironbgpd does when its memory runs out is reported, not judged. Whether
//! the run showed it is judged: one that the harness itself cut short, or in
//! which ironbgpd ended for another reason, is a failure.

use std::{
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use crate::{
    Options,
    host::Guard,
    ledger::{Outcome, Set},
    report::Case,
    rig::{Rig, Sabotage},
};

/// How long ironbgpd's end may come after the client's error.
const END: Duration = Duration::from_secs(10);

/// What cuts the run short, for the negative controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// The memory guard trips, and kills ironbgpd as it does.
    Guard,
    /// The receiver's thread ends.
    Receiver,
    /// ironbgpd is killed, with memory to spare.
    Daemon,
}

/// What was known when the loading had stopped.
#[derive(Clone, Debug, Default)]
struct End {
    /// Why the memory guard stopped the run, if it did.
    guard: Option<String>,
    receiver_gone: bool,
    /// How ironbgpd exited, and whether for lack of memory.
    exit: Option<(String, bool)>,
    /// What the client was told instead of "applied".
    client: Option<String>,
}

impl End {
    /// What the run showed, or why it showed nothing. The guard comes first:
    /// it kills ironbgpd, whose exit then says nothing.
    fn judge(&self) -> Result<String, String> {
        if let Some(why) = &self.guard {
            return Err(format!("not a result, the harness stopped the run: {why}"));
        }
        if self.receiver_gone {
            return Err("not a result, the receiver's thread ended during the run".into());
        }
        match (&self.exit, &self.client) {
            (Some((how, true)), _) => Ok(format!("ironbgpd ran out of memory ({how})")),
            (Some((how, false)), _) => Err(format!(
                "ironbgpd exited, but not for lack of memory ({how}): see ironbgpd.log"
            )),
            (None, Some(_)) => Err("a request failed with ironbgpd still running".into()),
            (None, None) => Ok(
                "ironbgpd did not run out of memory: it was still running at the most routes this \
                 run tries (--exhaust-max)"
                    .into(),
            ),
        }
    }
}

pub async fn run(
    options: &Options,
    guard: &Guard,
    dir: &Path,
    cap_mib: u32,
    cut: Option<Cut>,
) -> Case {
    let mut case = Case {
        name: format!("{} no limit, {cap_mib} MiB", options.family.label()),
        ..Case::default()
    };
    let none = Sabotage::default();
    let mut rig = match Rig::start(options, guard, dir, None, Some(cap_mib), none).await {
        Ok(rig) => rig,
        Err(e) => {
            case.error = Some(e);
            return case;
        }
    };
    rig.stop_urgent().await;
    let mut end = End::default();
    let mut applied = 0;
    let t0 = Instant::now();
    let mut last = t0;
    let mut held = 0;
    // Why it stops is worked out below, from what stays true once it is.
    while applied < options.exhaust_max && end.client.is_none() && rig.alive().is_ok() {
        let to = options
            .exhaust_max
            .min(applied.saturating_add(options.batch));
        rig.send(Set::Base, applied..to, Some(0)).await;
        let told = rig.last_outcomes().find(|o| **o != Outcome::Applied);
        end.client = told.map(|o| format!("{o:?}"));
        if end.client.is_none() {
            applied = to;
            last = Instant::now();
            held = held.max(rig.receiver.state().table.len());
        }
        match cut {
            Some(Cut::Guard) => {
                guard.tripped.store(true, Ordering::Relaxed);
                rig.daemon.kill();
            }
            Some(Cut::Receiver) => rig.receiver.end(),
            Some(Cut::Daemon) => rig.daemon.kill(),
            None => {}
        }
    }
    if end.client.is_some() || cut.is_some() {
        let deadline = Instant::now() + END;
        while rig.alive().is_ok() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    end.receiver_gone = !rig.receiver.is_alive();
    if let Some(how) = rig.daemon.exit() {
        end.exit = Some((how, rig.daemon.ran_out_of_memory().await));
    }
    // Last: it may have been the guard that killed ironbgpd.
    end.guard = guard.check().err();

    match end.judge() {
        Ok(shown) => case.notes.push(shown),
        Err(why) => case.error = Some(why),
    }
    if let Some(told) = end.client {
        case.notes.push(format!("the client was told: {told}"));
    }
    case.notes.push(format!(
        "{applied} routes were accepted in {:.1} s",
        (last - t0).as_secs_f64()
    ));
    {
        let s = rig.receiver.state();
        case.notes.push(format!(
            "the receiver held at least {held} routes before the end, {} after; sessions ended: {:?}",
            s.table.len(),
            s.ends()
        ));
    }
    case.figures.insert("routes", f64::from(applied));
    case
}

#[cfg(test)]
mod tests {
    use super::End;
    use crate::report::{Case, render};

    /// Whether the run counts as one, and what its report says.
    fn reported(end: &End) -> (bool, String) {
        let mut case = Case::default();
        match end.judge() {
            Ok(shown) => case.notes.push(shown),
            Err(why) => case.error = Some(why),
        }
        (case.passed(), render("t", "c", &[], &[case]))
    }

    fn killed(for_memory: bool) -> (String, bool) {
        ("killed by signal 9".into(), for_memory)
    }

    #[test]
    fn running_out_of_memory_is_the_result() {
        let (passed, report) = reported(&End {
            exit: Some(killed(true)),
            client: Some("transport error".into()),
            ..End::default()
        });
        assert!(passed && report.contains("ironbgpd ran out of memory"));
    }

    #[test]
    fn reaching_the_most_routes_says_that_memory_did_not_run_out() {
        let (passed, report) = reported(&End::default());
        assert!(passed && report.contains("did not run out of memory"));
        assert!(report.contains("--exhaust-max"));
    }

    #[test]
    fn a_run_the_harness_cut_short_fails_and_says_why() {
        let guard = Some("memory guard tripped".to_string());
        for exit in [None, Some(killed(false)), Some(killed(true))] {
            let (passed, report) = reported(&End {
                guard: guard.clone(),
                exit: exit.clone(),
                ..End::default()
            });
            assert!(!passed && report.contains("memory guard tripped"));
            let (passed, report) = reported(&End {
                receiver_gone: true,
                exit,
                ..End::default()
            });
            assert!(!passed && report.contains("the receiver's thread ended"));
        }
    }

    #[test]
    fn another_end_is_not_taken_for_a_lack_of_memory() {
        let (passed, report) = reported(&End {
            exit: Some(killed(false)),
            ..End::default()
        });
        assert!(!passed && report.contains("not for lack of memory"));
        let (passed, report) = reported(&End {
            client: Some("deadline".into()),
            ..End::default()
        });
        assert!(!passed && report.contains("still running"));
    }
}
