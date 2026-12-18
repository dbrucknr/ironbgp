//! The negative controls: each fault a check exists to catch, made on purpose
//! in a small run, with the checks that must fail named beforehand. A control
//! passes if those fail and no other does. A check nobody has seen fail is not
//! known to work (entry 2 of `TESTING_LESSONS.md`).

use std::{process::ExitCode, sync::atomic::Ordering, time::Duration};

use crate::{
    Options, climb,
    exhaust::{self, Cut},
    host::Guard,
    ledger::Set,
    receiver::Faults,
    report::{self, Case},
    rig::Sabotage,
};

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

/// A run of `limits exhaust`, and what it must come to.
struct Exhaustion {
    name: &'static str,
    cap_mib: u32,
    most: u32,
    cut: Option<Cut>,
    /// Whether the run may count as one.
    valid: bool,
    /// What its report must say.
    says: &'static str,
}

const EXHAUSTIONS: &[Exhaustion] = &[
    Exhaustion {
        name: "exhaust: memory runs out",
        cap_mib: 60,
        most: 400_000,
        cut: None,
        valid: true,
        says: "ironbgpd ran out of memory",
    },
    Exhaustion {
        name: "exhaust: memory does not run out",
        cap_mib: 1024,
        most: BASE,
        cut: None,
        valid: true,
        says: "did not run out of memory",
    },
    Exhaustion {
        name: "exhaust: the memory guard trips",
        cap_mib: 1024,
        most: 400_000,
        cut: Some(Cut::Guard),
        valid: false,
        says: "memory guard tripped",
    },
    Exhaustion {
        name: "exhaust: the receiver ends",
        cap_mib: 1024,
        most: 400_000,
        cut: Some(Cut::Receiver),
        valid: false,
        says: "the receiver's thread ended",
    },
    Exhaustion {
        name: "exhaust: ironbgpd is killed with memory to spare",
        cap_mib: 1024,
        most: 400_000,
        cut: Some(Cut::Daemon),
        valid: false,
        says: "not for lack of memory",
    },
];

/// Runs [`EXHAUSTIONS`]; returns whether each came to what it must.
async fn exhaustions(o: &Options, guard: &Guard, cases: &mut Vec<Case>) -> bool {
    let mut ok = true;
    for (k, x) in EXHAUSTIONS.iter().enumerate() {
        println!("control: {}", x.name);
        let small = Options {
            exhaust_max: x.most,
            ..o.clone()
        };
        let dir = o.work_dir.join(format!("exhaust-{k}"));
        let mut case = exhaust::run(&small, guard, &dir, x.cap_mib, x.cut).await;
        if x.cut == Some(Cut::Guard) {
            // It was only made to look tripped.
            guard.tripped.store(false, Ordering::Relaxed);
        }
        let said = case.error.iter().chain(&case.notes);
        let good = case.passed() == x.valid && said.clone().any(|s| s.contains(x.says));
        ok &= good;
        println!(
            "  {}: {}",
            if good { "ok" } else { "NOT AS EXPECTED" },
            said.cloned().collect::<Vec<_>>().join("; ")
        );
        case.name = x.name.into();
        cases.push(case);
    }
    ok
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
    ok &= exhaustions(&small, guard, &mut cases).await;
    let report = report::render("Negative controls", context, climb::COLUMNS, &cases);
    if let Err(e) = std::fs::write(o.work_dir.join("controls.md"), report) {
        eprintln!("controls.md: {e}");
        ok = false;
    }
    if ok {
        println!("every control was caught by the check it was made for, and by no other");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
