//! What each part of the lab can show: its scenarios, the evidence category
//! of each, the routers it runs against, and its catalogue of assertions with
//! a version (#289, #291).
//!
//! **A changed assertion gets a new version.** Raise a suite's catalogue
//! version when an assertion is added, removed or renamed, or when what makes
//! it pass changes: a limit, what it reads, what it leaves out. Raise a
//! scenario version when a scenario does something else. Results of different
//! versions are never counted together (`summary`). The test
//! `a_changed_catalogue_needs_a_new_version` notices changed names, and the
//! soak's changed limits; the rest is for the author and the reviewer.

use std::collections::BTreeSet;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::judge::router::Kind;
use crate::judge::scenarios::Scenario;

/// The four kinds of evidence a candidate needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// A router holds, and the wire carried, what the controller asked for.
    Interoperability,
    /// Traffic to a blocked address stops, and only that.
    Enforcement,
    /// The router is right again after a session, a process, a link, a host
    /// or a controller was lost.
    Recovery,
    /// Hours of work.
    SustainedLoad,
}

impl Category {
    pub const ALL: [Category; 4] = [
        Category::Interoperability,
        Category::Enforcement,
        Category::Recovery,
        Category::SustainedLoad,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Category::Interoperability => "interoperability",
            Category::Enforcement => "enforcement",
            Category::Recovery => "recovery",
            Category::SustainedLoad => "sustained load",
        }
    }
}

/// A part of the lab with scenarios and a catalogue of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Suite {
    /// `ironbgp-lab run`: `scenario.rs`.
    Block,
    /// `ironbgp-lab judge`: `judge/`.
    Judge,
    /// `ironbgp-lab soak`: `soak/`.
    Soak,
}

/// The soak's only scenario.
pub const SOAK: &str = "origination-soak";

impl Suite {
    pub const ALL: [Suite; 3] = [Suite::Block, Suite::Judge, Suite::Soak];

    /// The version of the suite's assertions: see the module's rule.
    #[must_use]
    pub fn catalogue_version(self) -> u32 {
        match self {
            Suite::Block | Suite::Judge => 1,
            // 2: blocks made while a load is being sent.
            Suite::Soak => 2,
        }
    }

    /// Every assertion the suite can make, in the order it lists them.
    #[must_use]
    pub fn assertions(self) -> Vec<String> {
        match self {
            Suite::Block => crate::scenario::id::ALL
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            Suite::Judge => {
                let mut seen = BTreeSet::new();
                let mut out = Vec::new();
                for s in Scenario::value_variants() {
                    for kind in Kind::value_variants() {
                        for gr in [false, true] {
                            for id in crate::judge::run::declared(*s, *kind, gr) {
                                if seen.insert(id.clone()) {
                                    out.push(id);
                                }
                            }
                        }
                    }
                }
                out
            }
            Suite::Soak => crate::soak::judge::ALL
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    /// The evidence files, relative to the run directory, without which a run
    /// cannot count as passed.
    #[must_use]
    pub fn needs(self) -> &'static [&'static str] {
        match self {
            Suite::Block => &[
                "run.json",
                "results.json",
                "captures/speaker-link.pcap",
                "captures/destination-link.pcap",
                "logs/speaker.log",
                "logs/router.log",
                "logs/fibmon.log",
                "probes/sender.jsonl",
                "probes/sink.jsonl",
            ],
            Suite::Judge => &[
                "run.json",
                "results.json",
                "judge.json",
                "ledger.jsonl",
                "captures/session.pcap",
                "logs/speaker.log",
            ],
            Suite::Soak => &[
                "plan.json",
                "report.json",
                "end.json",
                "requests.jsonl",
                "samples.jsonl",
                "checkpoints.jsonl",
                "capture/session.pcap",
                "logs/ironbgpd.log",
                "probes/sent.log",
                "probes/recv.log",
            ],
        }
    }
}

/// The category of one of the judge's scenarios.
#[must_use]
pub fn judge_category(s: Scenario) -> Category {
    let recovers = s.ends_sessions()
        || matches!(
            s,
            Scenario::PartitionShort
                | Scenario::Reconnect
                | Scenario::Cuts
                | Scenario::ControllerRestart
        );
    if recovers {
        Category::Recovery
    } else {
        Category::Interoperability
    }
}

/// The name a router has in the records.
#[must_use]
pub fn router_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Frr => "frr",
        Kind::Xrd => "xrd",
        Kind::Vjunos => "vjunos",
    }
}

/// One scenario against one router: a place a record can fill.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cell {
    pub category: Category,
    pub scenario: String,
    pub implementation: String,
}

/// Every place the lab can fill. What none of its records fills is a gap.
#[must_use]
pub fn cells() -> Vec<Cell> {
    let cell = |category, scenario: &str, implementation: &str| Cell {
        category,
        scenario: scenario.to_owned(),
        implementation: implementation.to_owned(),
    };
    let mut out = vec![
        cell(Category::Enforcement, crate::scenario::SCENARIO, "frr"),
        cell(Category::Enforcement, crate::scenario::SCENARIO, "ceos"),
        cell(Category::SustainedLoad, SOAK, "frr"),
        cell(Category::SustainedLoad, SOAK, "vjunos"),
    ];
    for s in Scenario::value_variants() {
        for kind in Kind::value_variants() {
            if s.runs_on(*kind) {
                out.push(cell(judge_category(*s), &s.name(), router_name(*kind)));
            }
        }
    }
    out.sort();
    out
}

/// Why a run of the judge does not make the assertion `id`, which another
/// scenario, router or setting does.
#[must_use]
pub fn not_applicable(id: &str, scenario: &str, implementation: &str) -> String {
    let only = |what: &str| format!("only {what}");
    if id.starts_with("judge.gr.") {
        only("with Graceful Restart, in the scenarios with the outage it is about")
    } else if id.starts_with("judge.limit.") {
        only("in the maximum-prefix scenario it is about")
    } else if id.starts_with("judge.refusal.") {
        only("in the scenarios that send routes the router refuses")
    } else if id == "judge.partition" {
        only("in the scenarios that cut the link")
    } else if id == "judge.host_loss" || id == "judge.recovery" {
        only("in host-loss")
    } else if id.starts_with("judge.corrected_peer.") {
        only("in corrected-peer")
    } else if id.starts_with("judge.latency.") {
        format!("{scenario} asks for changes while the router keeps the session down")
    } else {
        format!("the lab does not read this from {implementation}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soak::plan::{Limits, Params};

    /// FNV-1a, 64 bits.
    fn fingerprint(texts: &[String]) -> u64 {
        texts
            .iter()
            .flat_map(|t| t.bytes().chain(*b"\n"))
            .fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
    }

    /// The soak's requirements in words, with the agreed limits in them.
    fn soak_requirements() -> Vec<String> {
        let p = Params {
            routes: 1,
            duration: 1.0,
            steady: 1.0,
            burst: 1.0,
            quiet: 1.0,
            settle: 1.0,
            rate: 1.0,
            pool: 1,
            urgent: false,
            burst_sizes: vec![1],
            burst_gap: 1.0,
            batch: 1,
            seed: 1,
            sample: 1.0,
            router_read: 1.0,
            probe_rate: 1.0,
            toggle: 1.0,
            in_load: 8,
            load_rate: 0.0,
        };
        let l = Limits::agreed(&p);
        crate::soak::judge::ALL
            .iter()
            .map(|id| crate::soak::judge::requires(id, &p, &l))
            .collect()
    }

    #[test]
    fn a_changed_catalogue_needs_a_new_version() {
        // (suite, version, assertions, fingerprint). A mismatch means the
        // assertions changed: raise `catalogue_version`, then put the new
        // values here.
        for (suite, version, count, want) in [
            (Suite::Block, 1, 28, 0x4aa8_3bf4_e00f_c897),
            (Suite::Judge, 1, 54, 0xdb3e_2ba1_390f_fe47),
            (Suite::Soak, 2, 10, 0xf3f5_f831_22db_334f),
        ] {
            let mut texts = suite.assertions();
            texts.sort();
            assert_eq!(texts.len(), count, "{suite:?}: {texts:#?}");
            if suite == Suite::Soak {
                texts.extend(soak_requirements());
            }
            assert_eq!(
                (suite.catalogue_version(), fingerprint(&texts)),
                (version, want),
                "{suite:?}: the assertions changed; see this test's comment"
            );
        }
    }

    #[test]
    fn every_scenario_has_a_place_and_every_category_a_scenario() {
        let cells = cells();
        for c in Category::ALL {
            assert!(cells.iter().any(|x| x.category == c), "{c:?}");
        }
        for s in Scenario::value_variants() {
            assert!(cells.iter().any(|x| x.scenario == s.name()), "{}", s.name());
        }
        // FRR has no action that keeps the session and drops the excess.
        assert!(
            !cells
                .iter()
                .any(|x| x.scenario == "limit-discard" && x.implementation == "frr")
        );
    }
}
