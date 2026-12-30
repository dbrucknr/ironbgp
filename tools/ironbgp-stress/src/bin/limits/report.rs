//! What a run found: its checks, the component a failure points to, and the
//! report.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    time::{Duration, Instant},
};

/// One verdict on one phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub phase: String,
    pub pass: bool,
    pub detail: String,
}

/// What gave out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blame {
    pub component: &'static str,
    pub why: String,
}

/// How hard the receiver and the client worked in the current phase, and in
/// the first one that failed. A case goes on after a failure, and by its end
/// the figures of the failed phase would be gone.
#[derive(Debug)]
pub struct Watch {
    from: Instant,
    busy: Duration,
    delivered: Option<f64>,
    first: Option<Failure>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub phase: String,
    /// The share of the phase the receiver spent working.
    pub receiver_load: f64,
    /// The longest an urgent block of the phase was late in leaving the client.
    pub client_late: Duration,
}

impl Watch {
    /// A phase starts at `from`, the receiver having worked for `busy` so far.
    pub fn new(from: Instant, busy: Duration) -> Self {
        Self {
            from,
            busy,
            delivered: None,
            first: None,
        }
    }

    pub fn start(&mut self, from: Instant, busy: Duration) {
        (self.from, self.busy, self.delivered) = (from, busy, None);
    }

    pub fn from(&self) -> Instant {
        self.from
    }

    /// The share of the phase up to `at` the receiver spent working.
    pub fn load(&self, at: Instant, busy: Duration) -> f64 {
        let worked = busy.saturating_sub(self.busy).as_secs_f64();
        worked / at.duration_since(self.from).as_secs_f64().max(1e-9)
    }

    /// The phase's routes have arrived, or had their time. What follows in it
    /// is waiting, and would make a receiver that was the bottleneck look idle.
    pub fn delivered(&mut self, at: Instant, busy: Duration) {
        self.delivered = Some(self.load(at, busy));
    }

    /// A check failed in `phase`. Only the first counts: later ones may follow
    /// from it.
    pub fn failed(&mut self, phase: &str, at: Instant, busy: Duration, client_late: Duration) {
        if self.first.is_none() {
            let now = self.load(at, busy);
            self.first = Some(Failure {
                phase: phase.into(),
                receiver_load: self.delivered.map_or(now, |d| d.max(now)),
                client_late,
            });
        }
    }

    pub fn first(&self) -> Option<&Failure> {
        self.first.as_ref()
    }
}

/// What is known when something has failed.
#[derive(Clone, Debug, Default)]
pub struct Evidence {
    /// The harness killed the daemon to save the host.
    pub guard_tripped: bool,
    pub daemon_exit: Option<String>,
    pub receiver_alive: bool,
    /// The receiver could not decode a message.
    pub unreadable: bool,
    /// The share of the failed phase the receiver spent working.
    pub receiver_load: f64,
    /// The longest an urgent block was late in leaving the client.
    pub client_late: Duration,
}

/// Above this the receiver had too little idle time to have been waiting for
/// the daemon.
const SATURATED: f64 = 0.9;
/// Above this the client process itself was not getting its work done.
const LATE: Duration = Duration::from_millis(250);

/// The component a failure points to, the surest evidence first. A phase that
/// failed with every other component idle is ironbgpd's.
pub fn blame(e: &Evidence) -> Blame {
    let of = |component, why: String| Blame { component, why };
    if e.guard_tripped {
        return of(
            "the machine",
            "available memory fell below the guard, which killed ironbgpd".into(),
        );
    }
    if let Some(how) = &e.daemon_exit {
        return of("ironbgpd", format!("it exited: {how}"));
    }
    if !e.receiver_alive {
        return of("the receiver", "its thread ended".into());
    }
    if e.unreadable {
        return of(
            "ironbgpd or the receiver",
            "a message the receiver could not decode: compare it with the RFC".into(),
        );
    }
    if e.receiver_load > SATURATED {
        return of(
            "the receiver",
            format!("it was busy {:.0} % of the time", e.receiver_load * 100.0),
        );
    }
    if e.client_late > LATE {
        return of(
            "the client",
            format!("a block left it {:.0?} late", e.client_late),
        );
    }
    of(
        "ironbgpd",
        format!(
            "by elimination: it was running, the receiver was busy only {:.0} % of the time, and the client \
             was on time",
            e.receiver_load * 100.0
        ),
    )
}

/// One climb step or burst case.
#[derive(Clone, Debug, Default)]
pub struct Case {
    pub name: String,
    pub figures: BTreeMap<&'static str, f64>,
    pub checks: Vec<Check>,
    /// The case could not go on.
    pub error: Option<String>,
    pub blame: Option<Blame>,
    /// Figures only: whatever it finds is the result.
    pub notes: Vec<String>,
}

impl Case {
    pub fn passed(&self) -> bool {
        self.error.is_none() && self.checks.iter().all(|c| c.pass)
    }

    /// The names of the checks that failed, each once, in order.
    pub fn failed(&self) -> Vec<&'static str> {
        let mut names: Vec<_> = self.checks.iter().filter(|c| !c.pass).collect();
        names.sort_by_key(|c| c.name);
        names.dedup_by_key(|c| c.name);
        names.iter().map(|c| c.name).collect()
    }
}

/// The report, in Markdown: the verdicts, then the figures in `columns`, then
/// every check.
pub fn render(title: &str, context: &str, columns: &[&'static str], cases: &[Case]) -> String {
    let mut s = format!(
        "# {title}\n\n{context}\n\n## Verdicts\n\n| Case | Result | Why |\n|---|---|---|\n"
    );
    for c in cases {
        let result = match (c.passed(), c.checks.is_empty()) {
            (true, false) => "pass",
            (true, true) => "reported, not judged",
            (false, _) => "**FAIL**",
        };
        let mut why = Vec::new();
        if let Some(b) = &c.blame {
            why.push(format!("{} gave out: {}", b.component, b.why));
        }
        why.extend(c.error.clone());
        for f in c.checks.iter().filter(|f| !f.pass) {
            why.push(format!("{} ({}): {}", f.name, f.phase, f.detail));
        }
        why.extend(c.notes.iter().cloned());
        let _ = writeln!(s, "| {} | {result} | {} |", c.name, why.join("<br>"));
    }
    let used: Vec<_> = columns
        .iter()
        .filter(|k| cases.iter().any(|c| c.figures.contains_key(*k)))
        .collect();
    s.push_str("\n## Figures\n\n| Case |");
    for k in &used {
        let _ = write!(s, " {k} |");
    }
    s.push_str("\n|---|");
    s.push_str(&"---|".repeat(used.len()));
    s.push('\n');
    for c in cases {
        let _ = write!(s, "| {} |", c.name);
        for k in &used {
            match c.figures.get(*k) {
                Some(v) if v.fract() == 0.0 => _ = write!(s, " {v:.0} |"),
                Some(v) => _ = write!(s, " {v:.2} |"),
                None => s.push_str(" – |"),
            }
        }
        s.push('\n');
    }
    s.push_str(
        "\n## Checks\n\n| Case | Phase | Check | Result | Detail |\n|---|---|---|---|---|\n",
    );
    for c in cases {
        for k in &c.checks {
            let result = if k.pass { "pass" } else { "**FAIL**" };
            let _ = writeln!(
                s,
                "| {} | {} | {} | {result} | {} |",
                c.name, k.phase, k.name, k.detail
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_blamed_on_the_surest_evidence() {
        let idle = Evidence {
            receiver_alive: true,
            receiver_load: 0.2,
            ..Evidence::default()
        };
        let who = |e: &Evidence| blame(e).component;
        assert_eq!(who(&idle), "ironbgpd");
        let busy = Evidence {
            receiver_load: 0.95,
            ..idle.clone()
        };
        assert_eq!(who(&busy), "the receiver");
        let late = Evidence {
            client_late: Duration::from_millis(300),
            ..idle.clone()
        };
        assert_eq!(who(&late), "the client");
        let died = Evidence {
            daemon_exit: Some("killed by signal 9".into()),
            ..busy.clone()
        };
        assert_eq!(who(&died), "ironbgpd");
        // The guard's own SIGKILL is not the daemon's failure.
        let guarded = Evidence {
            guard_tripped: true,
            ..died
        };
        assert_eq!(who(&guarded), "the machine");
        let gone = Evidence {
            receiver_alive: false,
            ..idle.clone()
        };
        assert_eq!(who(&gone), "the receiver");
        let garbled = Evidence {
            unreadable: true,
            ..idle
        };
        assert_eq!(who(&garbled), "ironbgpd or the receiver");
    }

    /// The receiver is busy for 9.5 of the load's 10 s, then waits 5 s while
    /// the table is checked. The load fails. Two idle phases follow, of which
    /// one fails as well.
    #[test]
    fn the_blame_rests_on_the_phase_that_failed_first() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut w = Watch::new(t, s(0));
        let busy = Duration::from_millis(9_500);
        w.delivered(t + s(10), busy);
        w.failed("load", t + s(15), busy, s(0));
        w.start(t + s(15), busy);
        w.failed("rest", t + s(18), busy, s(1));
        w.start(t + s(20), busy);
        let f = w.first().expect("it failed");
        assert_eq!(f.phase, "load");
        assert!((f.receiver_load - 0.95).abs() < 1e-9, "{f:?}");
        assert_eq!(f.client_late, s(0));
        // A new phase starts from what was done before it.
        assert!(w.load(t + s(21), busy) < 1e-9);
    }

    #[test]
    fn a_case_fails_on_any_failed_check_and_names_each_once() {
        let check = |name, pass| Check {
            name,
            phase: "load".into(),
            pass,
            detail: String::new(),
        };
        let mut c = Case {
            checks: vec![check("settled", true)],
            ..Case::default()
        };
        assert!(c.passed());
        c.checks.push(check("session", false));
        c.checks.push(check("memory", false));
        c.checks.push(check("session", false));
        assert!(!c.passed());
        assert_eq!(c.failed(), ["memory", "session"]);
        let stopped = Case {
            error: Some("ironbgpd exited".into()),
            ..Case::default()
        };
        assert!(!stopped.passed());
    }
}
