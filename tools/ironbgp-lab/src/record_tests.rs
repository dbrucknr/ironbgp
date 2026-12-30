//! Run directories written here by hand, from what each file means, and one
//! change of them for each way a record must be refused.

use serde_json::json;

use super::*;
use crate::verdict::{AssertionResult, Outcome, Verdict};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// Of the one byte `x` (`printf x | sha256sum`).
const X: &str = "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881";

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lab-record-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn edit(&self, rel: &str, change: impl FnOnce(&mut Value)) {
        let mut v = read_json(&self.0, rel).unwrap();
        change(&mut v);
        self.put(rel, &v.to_string());
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.0.join(rel)).unwrap();
    }

    fn build(&self) -> Result<Record, String> {
        build(&self.0, COMMIT, None)
    }
}

fn image(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

fn identity(suite: Suite) -> Value {
    let (category, suite_name, scenario) = match suite {
        Suite::Block => ("enforcement", "block", "block-unblock"),
        Suite::Judge => ("interoperability", "judge", "low"),
        Suite::Soak => ("sustained-load", "soak", "origination-soak"),
    };
    json!({
        "what": {
            "run": format!("run-{suite_name}"), "category": category, "suite": suite_name,
            "scenario": scenario, "scenario_version": 1, "implementation": "frr",
            "workload": "1 cycle(s)", "seed": 7, "parameters": {"cycles": 1},
            "control": null, "other_limits": [],
        },
        "started": 1000.0,
        "harness": {"commit": COMMIT, "dirty": false},
        "speaker": {
            "image_id": image('a'),
            "built_from": {"commit": &COMMIT[..8], "dirty": false},
        },
        "topology": {
            "directory": "lab/frr-block", "topology_sha256": X, "configuration_sha256": X,
        },
        "host": {
            "architecture": "x86_64", "kernel": "Linux 7.2", "processors": 4,
            "containerlab": "0.83.0", "docker": "29.10.1",
        },
        "catalogue_version": 1,
    })
}

/// A run of `suite` that passed, whole.
fn run_dir(name: &str, suite: Suite) -> Dir {
    let d = Dir::new(name);
    for f in suite.needs() {
        d.put(f, "x");
    }
    d.put(IDENTITY, &identity(suite).to_string());
    d.put(ROUTER_VERSION, "FRRouting 10.7.1\n");
    let images = json!({
        "speaker": format!("ironbgp-lab:0123 {}", image('a')),
        "router": format!("quay.io/frr@sha256:00 {}", image('b')),
    });
    d.put(IMAGES, &images.to_string());
    match suite {
        Suite::Soak => {
            let findings: Vec<_> = suite
                .assertions()
                .iter()
                .map(|id| json!({"verdict": id, "what": "w", "measured": "m", "problem": null}))
                .collect();
            let report = json!({
                "passed": true, "incomplete": false, "failures": [], "findings": findings,
                "latency": [
                    {"during": "rest", "kind": "all", "cycles": null, "changes": 9, "lost": 0,
                     "p50_ms": 1.0, "p99_ms": 2.0, "worst_ms": 3.0},
                    {"during": "rest", "kind": "all", "cycles": [0, 1], "changes": 9, "lost": 0,
                     "p50_ms": 8.0, "p99_ms": 8.0, "worst_ms": 8.0},
                    {"during": "load", "kind": "all", "cycles": null, "changes": 9, "lost": 1,
                     "p50_ms": 1.0, "p99_ms": null, "worst_ms": null},
                ],
                "cycles": [{"cycle": 0, "peak_rss": 10.0}, {"cycle": 1, "peak_rss": 30.0},
                           {"cycle": 2, "peak_rss": 20.0}],
            });
            d.put("report.json", &report.to_string());
        }
        _ => results(&d, suite, |_| Some(Outcome::Pass)),
    }
    d
}

/// Writes `results.json` as a run does, through [`Verdict`]: `outcome` of
/// each assertion declared, or none.
fn results(d: &Dir, suite: Suite, outcome: impl Fn(&str) -> Option<Outcome>) {
    let declared = match suite {
        Suite::Block => suite.assertions(),
        _ => crate::judge::run::declared(
            crate::judge::scenarios::Scenario::Low,
            crate::judge::router::Kind::Frr,
            false,
        ),
    };
    let mut v = Verdict::new();
    for id in &declared {
        v.declare(id);
        if let Some(outcome) = outcome(id) {
            v.record(AssertionResult {
                id: id.clone(),
                context: String::new(),
                outcome,
                decided_at: 0.0,
                evidence: vec![],
            });
        }
    }
    let mut r = serde_json::to_value(v.finish()).unwrap();
    // Seconds, ten cycles: 0.1 to 1.0.
    r["measurements"] = (1..=10)
        .map(|n| json!({"fib_block": f64::from(n) / 10.0, "fib_unblock": null}))
        .collect();
    d.put("results.json", &r.to_string());
}

/// A record that is valid, for the summary's tests.
pub(crate) fn sample(suite: Suite) -> Record {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    run_dir(&format!("sample-{n}"), suite).build().unwrap()
}

#[test]
fn a_whole_run_of_each_suite_has_a_valid_record() {
    for suite in Suite::ALL {
        let d = run_dir(&format!("whole-{suite:?}"), suite);
        let r = d.build().unwrap();
        assert!(r.passed);
        let hash = |p: &str| {
            r.files
                .iter()
                .find(|f| f.path == p)
                .map(|f| (&f.sha256[..], f.bytes))
        };
        let capture = suite.needs().iter().find(|p| p.contains("pcap")).unwrap();
        assert_eq!(hash(capture), Some((X, 1)));
        write(&r, &d.0.join(RECORD)).unwrap();
        // Made again, it is the same: it does not hold itself.
        let again = d.build().unwrap();
        assert_eq!(again.files, r.files);
        let text = std::fs::read_to_string(d.0.join(RECORD)).unwrap();
        assert_eq!(Record::read(&text), Ok(r));
    }
}

#[test]
fn measurements_are_distributions_of_the_whole_run() {
    let block = run_dir("m-block", Suite::Block).build().unwrap();
    // Nearest rank of ten: the 5th, the 10th, the 10th.
    let m = &block.measurements["fib_block"];
    assert_eq!((m.unit.as_str(), m.count), ("ms", 10));
    for (is, want) in [(m.p50, 500.0), (m.p99, 1000.0), (m.max, 1000.0)] {
        assert!((is - want).abs() < 1e-6, "{m:?}");
    }
    assert!(!block.measurements.contains_key("fib_unblock"), "all null");

    let soak = run_dir("m-soak", Suite::Soak).build().unwrap();
    let rest = &soak.measurements["latency.rest.all"];
    assert!((rest.p99 - 2.0).abs() < 1e-9, "not an interval's: {rest:?}");
    // A change that never arrived leaves no percentile to state.
    assert!(!soak.measurements.contains_key("latency.load.all"));
    let rss = &soak.measurements["peak_rss.per_cycle"];
    assert!((rss.p50 - 20.0).abs() < 1e-9 && (rss.max - 30.0).abs() < 1e-9);
}

#[test]
fn a_run_that_passed_with_anything_missing_has_no_record() {
    for suite in Suite::ALL {
        let more = [IDENTITY, IMAGES, ROUTER_VERSION];
        for f in suite.needs().iter().chain(&more) {
            let d = run_dir("missing", suite);
            d.remove(f);
            let e = d.build().expect_err(f);
            let named = match *f {
                IMAGES => "no image of the router",
                ROUTER_VERSION => "no version reported",
                other => other,
            };
            assert!(e.contains(named), "{suite:?} without {f}: {e}");
        }
        // An empty capture is as good as none.
        let d = run_dir("empty", suite);
        let capture = suite.needs().iter().find(|p| p.contains("pcap")).unwrap();
        d.put(capture, "");
        assert!(d.build().unwrap_err().contains("is empty"));
    }
}

#[test]
fn a_run_that_broke_early_still_has_its_record() {
    let d = run_dir("broke", Suite::Block);
    results(&d, Suite::Block, |id| {
        (id == "harness.deploy").then(|| Outcome::Fail(format!("{}/x: no", d.0.display())))
    });
    for f in [IMAGES, ROUTER_VERSION, "captures/speaker-link.pcap"] {
        d.remove(f);
    }
    let r = d.build().unwrap();
    assert!(!r.passed && r.implementation_version.is_none());
    let of = |id: &str| r.assertions.iter().find(|a| a.id == id).unwrap();
    assert_eq!(of("harness.deploy").outcome, AssertionOutcome::Fail);
    // No path of the machine is kept.
    assert_eq!(of("harness.deploy").reason.as_deref(), Some("RUN/x: no"));
    assert_eq!(of("final.tcp").outcome, AssertionOutcome::NotRun);
}

#[test]
fn an_assertion_of_another_scenario_does_not_apply_and_says_why() {
    let r = run_dir("na", Suite::Judge).build().unwrap();
    let of = |id: &str| r.assertions.iter().find(|a| a.id == id).unwrap();
    assert_eq!(of("judge.rib.set.ipv4").outcome, AssertionOutcome::Pass);
    let cut = of("judge.partition");
    assert_eq!(cut.outcome, AssertionOutcome::NotApplicable);
    assert!(cut.reason.as_ref().unwrap().contains("cut the link"));
}

#[test]
fn a_verdict_that_contradicts_its_results_is_refused() {
    let d = run_dir("liar", Suite::Block);
    // One assertion was never checked, and one failed; the run says it passed.
    for outcome in [None, Some(Outcome::Fail("late".into()))] {
        results(&d, Suite::Block, |id| {
            if id == "traffic.target_blocked" {
                outcome.clone()
            } else {
                Some(Outcome::Pass)
            }
        });
        assert!(!d.build().unwrap().passed);
        d.edit("results.json", |v| v["passed"] = json!(true));
        d.edit("results.json", |v| v["failures"] = json!([]));
        assert!(d.build().unwrap_err().contains("passed, with a failed"));
    }
    let d = run_dir("unknown", Suite::Block);
    d.edit("results.json", |v| {
        let mut r = v["results"][0].clone();
        r["id"] = json!("typo");
        v["results"].as_array_mut().unwrap().push(r);
    });
    assert!(
        d.build()
            .unwrap_err()
            .contains("typo is not in the catalogue")
    );
}

#[test]
fn a_value_that_is_no_identity_is_refused() {
    for (at, value, says) in [
        ("/harness/commit", json!("exit Some(128)"), "commit"),
        ("/harness/commit", json!(&COMMIT[..8]), "full commit"),
        ("/speaker/image_id", json!("ironbgp-lab:x"), "digest"),
        ("/speaker/built_from/commit", json!("main"), "built from"),
        ("/topology/topology_sha256", json!(""), "SHA-256"),
        ("/host/kernel", json!(" "), "no kernel"),
        ("/host/processors", json!(0), "processor"),
        ("/what/scenario", json!(""), "no scenario"),
        ("/what/scenario_version", json!(0), "scenario version"),
        ("/what/category", json!("other"), "other"),
        ("/catalogue_version", json!(0), "catalogue version"),
        ("/started", json!(0.0), "start"),
    ] {
        let d = run_dir("invalid", Suite::Block);
        d.edit(IDENTITY, |v| *v.pointer_mut(at).unwrap() = value);
        let e = d.build().expect_err(at);
        assert!(e.contains(says), "{at}: {e}");
    }
    let d = run_dir("other-image", Suite::Block);
    d.edit(IMAGES, |v| {
        v["speaker"] = json!(format!("x {}", image('c')));
    });
    assert!(d.build().unwrap_err().contains("another image"));
}

/// Every place in `v` that holds an object's field, as a JSON pointer.
fn fields(v: &Value, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                out.push(format!("{at}/{k}"));
                fields(v, &format!("{at}/{k}"), out);
            }
        }
        // One of a list is as good as all.
        Value::Array(a) => {
            if let Some(v) = a.first() {
                fields(v, &format!("{at}/0"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn every_field_must_be_there_and_no_other() {
    let whole = serde_json::to_value(sample(Suite::Block)).unwrap();
    assert!(Record::read(&whole.to_string()).is_ok());
    let mut all = Vec::new();
    fields(&whole, "", &mut all);
    // What is inside these is the run's, not the schema's.
    let own = ["/identity/what/parameters/", "/measurements/", "/images/"];
    all.retain(|f| {
        own.iter()
            .all(|o| !f.starts_with(o) || (*o != own[0] && f[o.len()..].contains('/')))
    });
    assert!(all.len() > 45, "{all:#?}");
    for f in &all {
        let (parent, key) = f.rsplit_once('/').unwrap();
        let mut v = whole.clone();
        let object = v.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        object.remove(key);
        assert!(Record::read(&v.to_string()).is_err(), "without {f}");
        let mut v = whole.clone();
        let object = v.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        object.insert(format!("{key}_"), json!(1));
        assert!(Record::read(&v.to_string()).is_err(), "with {f}_");
    }
    let mut v = whole;
    v["schema"] = json!("ironbgp-lab.record/2");
    assert!(Record::read(&v.to_string()).unwrap_err().contains("schema"));
}

#[test]
fn the_readme_names_every_field() {
    let readme = include_str!("../../../lab/README.md");
    let (_, section) = readme.split_once("\n### The record\n").unwrap();
    let section = section.split("\n## ").next().unwrap();
    let whole = serde_json::to_value(sample(Suite::Block)).unwrap();
    let mut all = Vec::new();
    fields(&whole, "", &mut all);
    all.retain(|f| {
        !f.starts_with("/identity/what/parameters/")
            && !(f.matches('/').count() == 2
                && (f.starts_with("/measurements/") || f.starts_with("/images/")))
    });
    for f in all {
        let name = f.rsplit('/').next().unwrap();
        assert!(section.contains(&format!("`{name}`")), "{f}");
    }
    assert!(section.contains(SCHEMA));
}

#[test]
fn the_recipes_tag_says_what_an_image_was_built_from() {
    let rev = |c: &str, dirty| {
        Some(Revision {
            commit: c.into(),
            dirty,
        })
    };
    for (tag, want) in [
        ("ironbgp-lab:0123abcd-1797889515", rev("0123abcd", false)),
        (
            "ironbgp-lab:0123abcd-dirty-1797889515",
            rev("0123abcd", true),
        ),
        (
            "ironbgp-lab:0123abcd-1797889515-lab-mutants",
            rev("0123abcd", false),
        ),
        ("ghcr.io/dbrucknr/ironbgp:main", None),
        ("ironbgp-lab:latest", None),
        ("ironbgp-lab:0123abcd", None),
        ("ironbgp-lab:0123abcd-dirty", None),
        ("ironbgp-lab", None),
    ] {
        assert_eq!(built_from(tag), want, "{tag}");
    }
}

#[test]
fn a_topology_is_known_by_its_files_but_not_its_text() {
    let d = Dir::new("topology");
    for f in [
        "repo/lab/a/topology.clab.yml",
        "repo/lab/a/x.conf",
        "repo/lab/common/y",
    ] {
        d.put(f, "x");
    }
    let read = |file: &str| topology(&d.0.join("repo"), &d.0.join(file));
    let of = || read("repo/lab/a/topology.clab.yml").unwrap();
    let first = of();
    assert_eq!(first.directory.as_deref(), Some("lab/a"));
    assert_eq!(first.topology_sha256, X);
    d.put("repo/lab/a/README.md", "text");
    assert_eq!(of(), first);
    d.put("repo/lab/common/y", "z");
    assert_ne!(of().configuration_sha256, first.configuration_sha256);
    // Another directory than the repository's is not named.
    d.put("mine/topology.clab.yml", "x");
    let other = read("mine/topology.clab.yml").unwrap();
    assert_eq!(other.directory, None);
    assert!(read("repo/lab/common/topology.clab.yml").is_err());
    // A directory's second topology is known by its own file.
    std::fs::write(d.0.join("repo/lab/a/b.clab.yml"), "another").unwrap();
    let second = read("repo/lab/a/b.clab.yml").unwrap();
    assert_ne!(second.topology_sha256, first.topology_sha256);
    assert_eq!(of().topology_sha256, first.topology_sha256);
}

#[test]
fn a_file_that_cannot_be_hashed_is_an_error() {
    let d = Dir::new("hash");
    // More than one call's worth, and names sha256sum could take for options.
    for n in 0..501 {
        d.put(&format!("-{n:03}"), "x");
    }
    let files = hash_files(&d.0, &|_| true).unwrap();
    assert!(files.len() == 501 && files.iter().all(|f| f.sha256 == X));
    // sha256sum escapes such a name; its line is then not the one expected.
    d.put("a\\b", "x");
    assert!(hash_files(&d.0, &|_| true).is_err());
}
