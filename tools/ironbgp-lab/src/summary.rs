//! `ironbgp-lab records`: what the evidence records found say about one
//! commit, by category, scenario and router, and what nothing shows (#291).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use clap::ValueEnum as _;

use crate::catalogue::{Category, Cell, cells};
use crate::record::{IDENTITY, RECORD, RECORD_ERROR, Record};
use crate::scenario::Fault;

/// What was found under the paths given.
#[derive(Default)]
pub struct Found {
    pub records: Vec<Record>,
    /// Where a record should be and is not, or is not one, and why.
    pub bad: Vec<String>,
    /// Runs whose record was spoiled on purpose, and so have none.
    pub spoiled: Vec<String>,
}

impl Found {
    fn add(&mut self, at: &str, text: &str) {
        match Record::read(text) {
            Err(e) => self.bad.push(format!("{at}: {e}")),
            Ok(r) => {
                // The same record can be in a run directory and in a file of
                // records. Two that differ are two claims about one run.
                let run = |x: &Record| x.identity.what.run.clone();
                match self.records.iter().find(|x| run(x) == run(&r)) {
                    Some(same) if *same == r => {}
                    Some(_) => self
                        .bad
                        .push(format!("{at}: another record of run {}", run(&r))),
                    None => self.records.push(r),
                }
            }
        }
    }

    /// Reads a file of records, one a line (`.jsonl`), a single record, or
    /// every run directory in or up to two levels below a directory.
    ///
    /// # Errors
    ///
    /// When `path` cannot be read.
    pub fn read(&mut self, path: &Path) -> Result<(), String> {
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        if path.is_dir() {
            return self.read_dir(path, 2);
        }
        let text = std::fs::read_to_string(path).map_err(err)?;
        if path.extension().is_some_and(|x| x == "jsonl") {
            for (n, line) in text.lines().enumerate() {
                self.add(&format!("{} line {}", path.display(), n + 1), line);
            }
        } else {
            self.add(&path.display().to_string(), &text);
        }
        Ok(())
    }

    fn read_dir(&mut self, dir: &Path, deeper: u32) -> Result<(), String> {
        let err = |e: std::io::Error| format!("{}: {e}", dir.display());
        let record = dir.join(RECORD);
        if record.is_file() {
            return self.read(&record);
        }
        if dir.join(IDENTITY).is_file() {
            if spoiled(dir) {
                self.spoiled.push(dir.display().to_string());
                return Ok(());
            }
            let why = std::fs::read_to_string(dir.join(RECORD_ERROR))
                .unwrap_or_else(|_| "the run is under way, or was killed".into());
            self.bad.push(format!("{}: {why}", dir.display()));
            return Ok(());
        }
        if deeper > 0 {
            let mut below: Vec<_> = std::fs::read_dir(dir)
                .map_err(err)?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<_, _>>()
                .map_err(err)?;
            below.sort();
            for d in below.iter().filter(|d| d.is_dir()) {
                self.read_dir(d, deeper - 1)?;
            }
        }
        Ok(())
    }
}

/// Whether the run in `dir` is a control that must end without a record, and
/// did end.
fn spoiled(dir: &Path) -> bool {
    let faults = [Fault::IncompleteRecord, Fault::InvalidRecord]
        .map(|f| f.to_possible_value().map(|v| v.get_name().to_owned()));
    let control = std::fs::read_to_string(dir.join(IDENTITY))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["what"]["control"].as_str().map(str::to_owned));
    control.is_some() && faults.contains(&control) && dir.join(RECORD_ERROR).is_file()
}

/// Why a valid record is no evidence for the commit the harness was at.
#[must_use]
pub fn not_counted(r: &Record) -> Option<String> {
    let i = &r.identity;
    if let Some(c) = &i.what.control {
        return Some(format!("negative control {c}"));
    }
    if !i.what.other_limits.is_empty() {
        return Some(format!(
            "not the lab's limits: {}",
            i.what.other_limits.join(", ")
        ));
    }
    if i.harness.dirty {
        return Some("the checkout had changes".into());
    }
    // A later judgement of the run replaces the first one's verdicts.
    if r.judged_by.ends_with("-dirty") {
        return Some("judged by a checkout with changes".into());
    }
    match &i.speaker.built_from {
        None => Some("the image's tag does not say what it was built from".into()),
        Some(b) if b.dirty => Some("the image was built with changes".into()),
        Some(b) if !i.harness.commit.starts_with(&b.commit) => {
            Some(format!("the image was built from {}", b.commit))
        }
        Some(_) => None,
    }
}

/// Runs that may be counted together: the same versions and the same amount
/// of work. Ordered by version, so the last is the newest.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Group {
    scenario_version: u32,
    catalogue_version: u32,
    router_version: String,
    /// In words, which leave most of the parameters out.
    workload: String,
    /// Every parameter but the seed, by name.
    parameters: BTreeMap<String, String>,
}

impl Group {
    /// The workload, with the parameters that tell it from the others of
    /// `all` that are described in the same words.
    fn described(&self, all: &BTreeMap<Self, (usize, usize)>) -> String {
        let mut text = self.workload.clone();
        let alike: Vec<_> = all.keys().filter(|g| g.workload == self.workload).collect();
        let names: BTreeSet<_> = alike.iter().flat_map(|g| g.parameters.keys()).collect();
        for name in names {
            let mine = self.parameters.get(name);
            if alike.iter().any(|g| g.parameters.get(name) != mine) {
                let _ = write!(text, ", {name} {}", mine.map_or("not given", |v| v));
            }
        }
        text
    }
}

/// What a record's run was asked to do. The seed only orders the same work.
fn parameters(r: &Record) -> BTreeMap<String, String> {
    let all = r.identity.what.parameters.as_object();
    all.into_iter()
        .flatten()
        .filter(|(name, _)| *name != "seed")
        .map(|(name, value)| (name.clone(), value.to_string()))
        .collect()
}

/// The summary for `commit`, a full commit ID.
#[must_use]
pub fn render(found: &Found, commit: &str) -> String {
    let ours: Vec<&Record> = found
        .records
        .iter()
        .filter(|r| r.identity.harness.commit == commit)
        .collect();
    let mut groups: BTreeMap<Cell, BTreeMap<Group, (usize, usize)>> = BTreeMap::new();
    let mut set_aside = Vec::new();
    for r in &ours {
        let w = &r.identity.what;
        if let Some(why) = not_counted(r) {
            let verdict = if r.passed { "passed" } else { "failed" };
            set_aside.push(format!("{} ({verdict}): {why}", w.run));
            continue;
        }
        let cell = Cell {
            category: w.category,
            scenario: w.scenario.clone(),
            implementation: w.implementation.clone(),
        };
        let mut workload = w.workload.clone();
        if r.identity.topology.directory.is_none() {
            workload += ", a topology of the operator's";
        }
        let group = Group {
            scenario_version: w.scenario_version,
            catalogue_version: r.identity.catalogue_version,
            router_version: r
                .implementation_version
                .clone()
                .unwrap_or_else(|| "version not read".into()),
            workload,
            parameters: parameters(r),
        };
        let n = groups
            .entry(cell)
            .or_default()
            .entry(group)
            .or_insert((0, 0));
        n.0 += usize::from(r.passed);
        n.1 += 1;
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Commit {commit}: {} record(s), {} not counted; {} of other commits; {} unusable",
        ours.len(),
        set_aside.len(),
        found.records.len() - ours.len(),
        found.bad.len()
    );
    let mut places = cells();
    places.extend(groups.keys().cloned());
    places.sort();
    places.dedup();
    for category in Category::ALL {
        let _ = writeln!(out, "\n{}", category.name());
        let mut gaps: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut all = 0;
        for cell in places.iter().filter(|c| c.category == category) {
            all += 1;
            let Some(groups) = groups.get(cell) else {
                gaps.entry(&cell.implementation)
                    .or_default()
                    .push(&cell.scenario);
                continue;
            };
            for (g, (passed, runs)) in groups {
                let _ = writeln!(
                    out,
                    "  {} {} / {}: {passed} of {runs} passed; {}; {}; scenario version {}, assertions version {}",
                    if passed == runs { "PASS" } else { "FAIL" },
                    cell.scenario,
                    cell.implementation,
                    g.described(groups),
                    g.router_version,
                    g.scenario_version,
                    g.catalogue_version
                );
            }
        }
        let none: usize = gaps.values().map(Vec::len).sum();
        let _ = writeln!(out, "  no record for {none} of {all}:");
        for (router, scenarios) in gaps {
            let _ = writeln!(out, "    {router}: {}", scenarios.join(", "));
        }
    }
    for (title, lines) in [
        ("Not counted", &set_aside),
        ("Without a record on purpose", &found.spoiled),
        ("Unusable", &found.bad),
    ] {
        if !lines.is_empty() {
            let _ = writeln!(out, "\n{title}");
            for l in lines {
                let _ = writeln!(out, "  {l}");
            }
        }
    }
    out
}

/// The records of `commit`, one a line, to be kept with a release; and the
/// runs left out, because they were made on a topology of the operator's.
///
/// # Errors
///
/// When there is none to keep.
pub fn export(found: &Found, commit: &str) -> Result<(String, Vec<String>), String> {
    let (mut text, mut left) = (String::new(), Vec::new());
    for r in &found.records {
        if r.identity.harness.commit != commit {
            continue;
        }
        if r.identity.topology.directory.is_none() {
            left.push(r.identity.what.run.clone());
            continue;
        }
        text += &serde_json::to_string(r).map_err(|e| e.to_string())?;
        text.push('\n');
    }
    if text.is_empty() {
        return Err(format!("no record of {commit} to keep"));
    }
    Ok((text, left))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::Suite;
    use crate::record::tests::sample;

    fn record(run: &str, change: impl FnOnce(&mut Record)) -> Record {
        let mut r = sample(Suite::Block);
        r.identity.what.run = run.into();
        change(&mut r);
        r
    }

    fn found(records: Vec<Record>) -> Found {
        Found {
            records,
            ..Found::default()
        }
    }

    fn commit() -> String {
        sample(Suite::Block).identity.harness.commit
    }

    #[test]
    fn records_are_counted_by_category_and_router_and_the_rest_is_a_gap() {
        let text = render(
            &found(vec![
                record("a", |_| {}),
                record("b", |r| r.passed = false),
                sample(Suite::Soak),
                record("elsewhere", |r| r.identity.harness.commit = "f".repeat(40)),
            ]),
            &commit(),
        );
        assert!(
            text.contains(": 3 record(s), 0 not counted; 1 of other commits"),
            "{text}"
        );
        // One failed run is not outvoted by another that passed.
        assert!(
            text.contains("FAIL block-unblock / frr: 1 of 2 passed"),
            "{text}"
        );
        assert!(
            text.contains("PASS origination-soak / frr: 1 of 1 passed"),
            "{text}"
        );
        assert!(
            text.contains("no record for 1 of 2:\n    ceos: block-unblock"),
            "{text}"
        );
        assert!(
            text.contains("no record for 1 of 2:\n    vjunos: origination-soak"),
            "{text}"
        );
        assert!(text.contains("    xrd: "), "{text}");
    }

    #[test]
    fn results_of_different_versions_are_not_counted_together() {
        for change in [
            (|r: &mut Record| r.identity.catalogue_version = 2) as fn(&mut Record),
            |r| r.identity.what.scenario_version = 2,
            |r| r.implementation_version = Some("FRRouting 10.8".into()),
            |r| r.identity.what.workload = "10 cycle(s)".into(),
        ] {
            let text = render(
                &found(vec![record("a", |_| {}), record("b", change)]),
                &commit(),
            );
            assert_eq!(text.matches("1 of 1 passed").count(), 2, "{text}");
            assert!(!text.contains("of 2 passed"), "{text}");
        }
        // Another seed is the same work.
        let same = render(
            &found(vec![
                record("a", |_| {}),
                record("b", |r| r.identity.what.parameters["seed"] = 2.into()),
            ]),
            &commit(),
        );
        assert!(same.contains("2 of 2 passed"), "{same}");
    }

    /// Codex on #776: `--routes-v6`, or a soak's rate, is not in the words the
    /// workload is described in, and one load's pass is not another's.
    #[test]
    fn runs_of_another_load_in_the_same_words_are_told_apart() {
        let v6 = |r: &mut Record| r.identity.what.parameters["routes_v6"] = 5000.into();
        let failed = |r: &mut Record| r.passed = false;
        let text = render(
            &found(vec![record("a", v6), record("b", failed)]),
            &commit(),
        );
        let line = |start: &str| {
            text.lines()
                .find(|l| l.trim_start().starts_with(start))
                .unwrap_or_else(|| panic!("no {start}: {text}"))
        };
        assert!(line("PASS block").contains(", routes_v6 5000;"), "{text}");
        assert!(
            line("FAIL block").contains(", routes_v6 not given;"),
            "{text}"
        );
        assert!(!text.contains("of 2 passed"), "{text}");
    }

    #[test]
    fn a_run_that_says_nothing_about_the_commit_is_not_counted() {
        for (change, why) in [
            (
                (|r: &mut Record| r.identity.what.control = Some("no-discard".into()))
                    as fn(&mut Record),
                "negative control no-discard",
            ),
            (
                |r| r.identity.what.other_limits = vec!["l".into()],
                "not the lab's limits",
            ),
            (|r| r.identity.harness.dirty = true, "checkout had changes"),
            (
                |r| r.judged_by += "-dirty",
                "judged by a checkout with changes",
            ),
            (|r| r.identity.speaker.built_from = None, "does not say"),
            (
                |r| r.identity.speaker.built_from.as_mut().unwrap().dirty = true,
                "built with changes",
            ),
            (
                |r| r.identity.speaker.built_from.as_mut().unwrap().commit = "fffffff".into(),
                "built from fffffff",
            ),
        ] {
            let text = render(&found(vec![record("a", change)]), &commit());
            assert!(text.contains("1 record(s), 1 not counted"), "{text}");
            assert!(text.contains(why), "{text}");
            assert!(!text.contains("PASS"), "{text}");
        }
    }

    #[test]
    fn a_run_directory_without_a_valid_record_is_reported() {
        let root = std::env::temp_dir().join(format!("lab-records-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "group/good",
            "torn",
            "killed",
            "failed",
            "spoiled",
            "not-a-run",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let put = |rel: &str, text: &str| std::fs::write(root.join(rel), text).unwrap();
        let good = serde_json::to_string(&record("good", |_| {})).unwrap();
        put("group/good/record.json", &good);
        put("torn/record.json", &good[..good.len() / 2]);
        put("killed/identity.json", "{}");
        put("failed/identity.json", "{}");
        put("failed/record-error.txt", "no capture");
        // The control of the record: it must have none, once it has ended.
        let control = r#"{"what": {"control": "invalid-record"}}"#;
        put("spoiled/identity.json", control);
        put("spoiled/record-error.txt", "no digest");
        let mut f = Found::default();
        f.read(&root).unwrap();
        assert_eq!((f.records.len(), f.spoiled.len()), (1, 1));
        let bad = f.bad.join("\n");
        assert_eq!(f.bad.len(), 3, "{bad}");
        assert!(
            bad.contains("was killed") && bad.contains("no capture"),
            "{bad}"
        );

        // The same record in a file of records is the same; another is not.
        let (text, left) = export(&f, &commit()).unwrap();
        assert!(text.lines().count() == 1 && left.is_empty());
        put("kept.jsonl", &text);
        f.read(&root.join("kept.jsonl")).unwrap();
        assert_eq!((f.records.len(), f.bad.len()), (1, 3));
        put("other.jsonl", &text.replace("7.2", "7.3"));
        f.read(&root.join("other.jsonl")).unwrap();
        assert!(
            f.bad[3].contains("another record of run good"),
            "{:?}",
            f.bad
        );
        assert!(f.read(&root.join("absent")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_record_of_the_operators_own_topology_is_not_exported() {
        let own = |r: &mut Record| r.identity.topology.directory = None;
        let f = found(vec![record("ours", |_| {}), record("theirs", own)]);
        let (text, left) = export(&f, &commit()).unwrap();
        assert!(text.contains("ours") && !text.contains("theirs"));
        assert_eq!(left, ["theirs"]);
        assert!(render(&f, &commit()).contains("a topology of the operator's"));
        assert!(export(&found(vec![record("theirs", own)]), &commit()).is_err());
    }
}
