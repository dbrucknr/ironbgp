//! The negative controls: each fault a check exists to catch, made on purpose
//! in a small run, with the checks that must fail named beforehand. A control
//! passes if those fail and no other does. A check nobody has seen fail is not
//! known to work (entry 2 of `TESTING_LESSONS.md`).

use std::{process::ExitCode, time::Duration};

use crate::{Options, climb, host::Guard, ledger::Set, receiver::Faults, report, rig::Sabotage};

const BASE: u32 = 20_000;

struct Control {
    name: &'static str,
    sabotage: Sabotage,
    /// The checks that must fail, in order of name. `"stopped"` stands for a
    /// case that could not go on.
    fails: &'static [&'static str],
}

fn all(o: &Options) -> Vec<Control> {
    let none = Sabotage::default();
    // The first half of the table is replaced and then withdrawn (`--changes`);
    // the second stays until the end.
    let stays = Set::Base.prefix(o.family, BASE - 1);
    let goes = Set::Base.prefix(o.family, 1);
    let faults = |faults| Sabotage { faults, ..none };
    let control = |name, sabotage, fails| Control {
        name,
        sabotage,
        fails,
    };
    vec![
        control("nothing", none, &[]),
        control(
            "a lost route",
            faults(Faults {
                lose: Some(stays),
                ..Faults::default()
            }),
            &["missing-routes", "settled"],
        ),
        control(
            "a stale route after announce, replace and withdraw",
            faults(Faults {
                keep: Some(goes),
                ..Faults::default()
            }),
            &["settled", "stale-routes"],
        ),
        control(
            "late blocks",
            Sabotage {
                hold_back: Some(Duration::from_secs(1)),
                ..none
            },
            &["block-latency"],
        ),
        control(
            "an error in the daemon's log",
            Sabotage {
                log_error: true,
                ..none
            },
            &["daemon-log"],
        ),
        control(
            "a limit that does not refuse",
            Sabotage {
                no_limit: true,
                ..none
            },
            &["limit"],
        ),
        control(
            "a refusal the client did not report",
            Sabotage {
                hide_refusals: true,
                ..none
            },
            &["missing-routes", "refusals-reported", "settled"],
        ),
    ]
}

pub async fn run(o: &Options, guard: &Guard, context: &str) -> ExitCode {
    let small = Options {
        changes: BASE / 2,
        settle_secs: 8,
        ..o.clone()
    };
    let mut cases = Vec::new();
    let mut ok = true;
    for (k, c) in all(o).into_iter().enumerate() {
        println!("control: {}", c.name);
        let dir = o.work_dir.join(format!("control-{k}"));
        let mut case = climb::step(&small, guard, &dir, BASE, c.sabotage).await;
        let mut failed: Vec<&str> = case.failed();
        if case.error.is_some() {
            failed.push("stopped");
        }
        let good = failed == c.fails;
        ok &= good;
        println!(
            "  {}: failed {failed:?}, expected {:?}",
            if good { "ok" } else { "NOT CAUGHT AS EXPECTED" },
            c.fails
        );
        case.name = format!("{} / {}", c.name, case.name);
        cases.push(case);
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
