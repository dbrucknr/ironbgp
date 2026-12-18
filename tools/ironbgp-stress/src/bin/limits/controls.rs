//! The negative controls: each fault a check exists to catch, made on purpose
//! in a small run, with the checks that must fail named beforehand. A control
//! passes if those fail and no other does. A check nobody has seen fail is not
//! known to work (entry 2 of `TESTING_LESSONS.md`).

use std::{process::ExitCode, time::Duration};

use crate::{
    Options,
    bursts::{self, Interference, Reader},
    climb,
    host::Guard,
    ledger::Set,
    receiver::Faults,
    report::{self, Case},
    rig::Sabotage,
};

const BASE: u32 = 20_000;
const BURST: u32 = 80_000;

enum Scenario {
    Climb,
    Bursts(Reader, Interference),
}

struct Control {
    name: &'static str,
    scenario: Scenario,
    sabotage: Sabotage,
    /// The checks that must fail, in order of name. `"stopped"` stands for a
    /// case that could not go on.
    fails: &'static [&'static str],
    /// One that may, depending on when the fault lands.
    may_fail: &'static [&'static str],
}

#[allow(clippy::too_many_lines)] // a table
fn all(o: &Options) -> Vec<Control> {
    let none = Sabotage::default();
    // In the second half of the burst, which stays, and in the first, which is
    // withdrawn at its end.
    let stays = Set::Burst.prefix(o.family, BURST - 1);
    let goes = Set::Burst.prefix(o.family, 0);
    let faults = |faults| Sabotage { faults, ..none };
    let control = |name, scenario, sabotage, fails| Control {
        name,
        scenario,
        sabotage,
        fails,
        may_fail: &[],
    };
    let burst = |i| Scenario::Bursts(Reader::Steady, i);
    vec![
        control("nothing (burst)", burst(Interference::None), none, &[]),
        control("nothing (climb)", Scenario::Climb, none, &[]),
        control(
            "a lost route",
            burst(Interference::None),
            faults(Faults {
                lose: Some(stays),
                ..Faults::default()
            }),
            &["missing-routes", "settled"],
        ),
        control(
            "a stale route after announce and withdraw",
            burst(Interference::None),
            faults(Faults {
                keep: Some(goes),
                ..Faults::default()
            }),
            &["settled", "stale-routes"],
        ),
        control(
            "a wrong attribute",
            burst(Interference::WrongAttributes),
            none,
            &["settled", "wrong-attributes"],
        ),
        control(
            "late blocks",
            Scenario::Climb,
            Sabotage {
                hold_back: Some(Duration::from_secs(1)),
                ..none
            },
            &["block-latency"],
        ),
        control(
            "an error in the daemon's log",
            Scenario::Climb,
            Sabotage {
                log_error: true,
                ..none
            },
            &["daemon-log"],
        ),
        control(
            "memory that does not come back",
            burst(Interference::BeforeAnyRoute),
            none,
            &["memory"],
        ),
        control(
            "a session reset nobody reported",
            burst(Interference::Reset),
            none,
            &["session"],
        ),
        // Once, as it must, but for another reason and too early.
        control(
            "a session that must end is ended by a reset",
            Scenario::Bursts(Reader::SilentPastHold, Interference::Reset),
            none,
            &["session-end"],
        ),
        control(
            "a limit that does not refuse",
            Scenario::Climb,
            Sabotage {
                no_limit: true,
                ..none
            },
            &["limit"],
        ),
        control(
            "a refusal the client did not report",
            Scenario::Climb,
            Sabotage {
                hide_refusals: true,
                ..none
            },
            &["missing-routes", "refusals-reported", "settled"],
        ),
        Control {
            name: "a receiver that never reads again",
            scenario: burst(Interference::Deaf),
            sabotage: none,
            fails: &["block-latency", "missing-routes", "settled"],
            // An urgent block it took in just before, whose withdrawal it did not.
            may_fail: &["stale-routes"],
        },
        Control {
            name: "ironbgpd killed",
            scenario: burst(Interference::Kill),
            sabotage: none,
            fails: &["stopped"],
            may_fail: &["requests"],
        },
    ]
}

/// Whether `failed` is what the control calls for.
fn caught(failed: &[&str], must: &[&str], may: &[&str]) -> bool {
    must.iter().all(|m| failed.contains(m))
        && failed.iter().all(|f| must.contains(f) || may.contains(f))
}

pub async fn run(o: &Options, guard: &Guard, context: &str) -> ExitCode {
    let small = Options {
        base: BASE,
        bursts: vec![BURST],
        connections: 1,
        changes: BASE / 2,
        settle_secs: 8,
        // Longer than jemalloc's default decay of 10 s (`dirty_decay_ms`).
        memory_secs: 25,
        ..o.clone()
    };
    let mut cases = Vec::new();
    let mut ok = true;
    for (k, c) in all(o).into_iter().enumerate() {
        println!("control: {}", c.name);
        let dir = o.work_dir.join(format!("control-{k}"));
        let ran = match c.scenario {
            Scenario::Climb => vec![climb::step(&small, guard, &dir, BASE, c.sabotage).await],
            Scenario::Bursts(reader, i) => {
                bursts::reader(&small, guard, &dir, reader, c.sabotage, i).await
            }
        };
        let mut failed: Vec<&str> = ran.iter().flat_map(Case::failed).collect();
        if ran.iter().any(|c| c.error.is_some()) {
            failed.push("stopped");
        }
        failed.sort_unstable();
        let good = caught(&failed, c.fails, c.may_fail);
        ok &= good;
        println!(
            "  {}: failed {failed:?}, expected {:?}",
            if good { "ok" } else { "NOT CAUGHT AS EXPECTED" },
            c.fails
        );
        for mut case in ran {
            case.name = format!("{} / {}", c.name, case.name);
            cases.push(case);
        }
    }
    let report = report::render("Negative controls", context, climb::COLUMNS, &cases);
    let _ = std::fs::write(o.work_dir.join("controls.md"), report);
    if ok {
        println!("every control was caught by the check it was made for, and by no other");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::caught;

    #[test]
    fn a_control_needs_its_own_check_to_fail_and_no_other() {
        assert!(caught(&["session"], &["session"], &[]));
        assert!(!caught(&[], &["session"], &[]), "not caught");
        assert!(!caught(&["memory"], &["session"], &[]), "another check");
        assert!(!caught(&["memory", "session"], &["session"], &[]));
        assert!(caught(&["memory", "session"], &["session"], &["memory"]));
        assert!(caught(&[], &[], &[]), "nothing broken, nothing failed");
    }
}
