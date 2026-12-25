//! The evidence record: one small JSON file per run, `record.json`, the same
//! for every part of the lab (#291, ADR-118). `lab/README.md` documents its
//! fields; [`Record::read`] is the schema.
//!
//! What is known before the run is written first, as `identity.json`, and
//! nothing is deployed when it cannot be found out. The rest is taken from
//! the run directory at the end. A run whose record is incomplete or invalid
//! fails, whatever its assertions said.
//!
//! A record holds no host name, path of the machine or image name of the
//! operator's: it is made to be kept with a release.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalogue::{Category, Suite, not_applicable};
use crate::exec::{now, run_ok};
use crate::lab::Lab;

/// Raised when a field is added, removed or changes its meaning.
pub const SCHEMA: &str = "ironbgp-lab.record/1";
pub const RECORD: &str = "record.json";
pub const IDENTITY: &str = "identity.json";
/// Written by every run once its lab is up.
pub const IMAGES: &str = "images.json";
pub const ROUTER_VERSION: &str = "router/version-reported.txt";
/// Why a run has no record.
pub const RECORD_ERROR: &str = "record-error.txt";

/// A commit, and whether the files differed from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub commit: String,
    pub dirty: bool,
}

/// The ironbgpd image that was tested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Speaker {
    pub image_id: String,
    /// What it was built from, by the tag the recipes give it
    /// (`ironbgp-lab:<commit>[-dirty]-<time>`); null for any other tag. The
    /// commit is as short as the tag has it.
    #[serde(deserialize_with = "stated")]
    pub built_from: Option<Revision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Topology {
    /// The directory in the repository; null when the run was given another
    /// one, whose record stays with whoever made it.
    #[serde(deserialize_with = "stated")]
    pub directory: Option<String>,
    /// SHA-256 of the topology file the lab was deployed from.
    pub topology_sha256: String,
    /// SHA-256 of the `sha256sum` listing of every file in the directory and
    /// in `lab/common` but the `.md` ones.
    pub configuration_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub architecture: String,
    pub kernel: String,
    pub processors: u32,
    pub containerlab: String,
    pub docker: String,
}

/// What the caller of [`identify`] says about its run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct What {
    /// The run's unique name, which is its lab's.
    pub run: String,
    pub category: Category,
    pub suite: Suite,
    pub scenario: String,
    pub scenario_version: u32,
    /// The receiving router: `frr`, `ceos`, `xrd` or `vjunos`.
    pub implementation: String,
    /// The parameters that say how much was asked for, in words.
    pub workload: String,
    #[serde(deserialize_with = "stated")]
    pub seed: Option<u64>,
    /// Every parameter.
    pub parameters: Value,
    /// The defect or fault put in on purpose, of a negative control.
    #[serde(deserialize_with = "stated")]
    pub control: Option<String>,
    /// Limits that are not the lab's own. Such a run is no evidence for them.
    pub other_limits: Vec<String>,
}

/// What is known before anything is deployed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub what: What,
    /// Seconds since the Unix epoch.
    pub started: f64,
    /// The checkout the harness ran from.
    pub harness: Revision,
    pub speaker: Speaker,
    pub topology: Topology,
    pub host: Host,
    /// The version of the suite's assertions that the run was judged by.
    pub catalogue_version: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionOutcome {
    Pass,
    Fail,
    /// The scenario does not make it, for the reason given.
    NotApplicable,
    /// The scenario had to make it and did not. It fails the run.
    NotRun,
}

/// One assertion of the catalogue, over all the times it was checked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub id: String,
    pub outcome: AssertionOutcome,
    /// Of the first failure, or why it does not apply.
    #[serde(deserialize_with = "stated")]
    pub reason: Option<String>,
    pub checked: usize,
    pub failed: usize,
}

/// A distribution of one measured value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub unit: String,
    pub count: usize,
    pub p50: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// Null unless it names a digest: another name is the operator's.
    #[serde(deserialize_with = "stated")]
    pub reference: Option<String>,
    pub id: String,
}

/// One file of the run directory. The file may expire; this stays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema: String,
    pub identity: Identity,
    /// The checkout whose build reached the verdicts: `git describe --always
    /// --dirty`. Not the harness's when a run was judged again.
    pub judged_by: String,
    /// When this record was made, seconds since the Unix epoch.
    pub recorded: f64,
    /// What the router says it is; null if it could not be asked.
    #[serde(deserialize_with = "stated")]
    pub implementation_version: Option<String>,
    /// By node.
    pub images: BTreeMap<String, Image>,
    pub passed: bool,
    /// Why the run did not get to its end, if it did not.
    #[serde(deserialize_with = "stated")]
    pub interrupted: Option<String>,
    pub assertions: Vec<Assertion>,
    pub measurements: BTreeMap<String, Measurement>,
    pub files: Vec<File>,
}

/// A field that may be null, and may not be left out.
fn stated<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(d)
}

fn is_hex(s: &str, len: std::ops::RangeInclusive<usize>) -> bool {
    len.contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_image_id(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| is_hex(h, 64..=64))
}

impl Identity {
    /// Every way this is not a usable identity.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let w = &self.what;
        let mut bad = Vec::new();
        let mut need = |ok: bool, what: &str| {
            if !ok {
                bad.push(what.to_owned());
            }
        };
        for (name, text) in [
            ("run", &w.run),
            ("scenario", &w.scenario),
            ("implementation", &w.implementation),
            ("workload", &w.workload),
            ("architecture", &self.host.architecture),
            ("kernel", &self.host.kernel),
            ("containerlab version", &self.host.containerlab),
            ("docker version", &self.host.docker),
        ] {
            need(!text.trim().is_empty(), &format!("no {name}"));
        }
        need(w.scenario_version > 0, "scenario version 0");
        need(self.catalogue_version > 0, "catalogue version 0");
        need(w.parameters.is_object(), "no parameters");
        need(
            self.started.is_finite() && self.started > 0.0,
            "no start time",
        );
        need(self.host.processors > 0, "no processor count");
        need(
            is_hex(&self.harness.commit, 40..=40),
            "the harness's commit is not a full commit ID",
        );
        need(
            is_image_id(&self.speaker.image_id),
            "the ironbgpd image's ID is not a digest",
        );
        need(
            self.speaker
                .built_from
                .as_ref()
                .is_none_or(|r| is_hex(&r.commit, 7..=40)),
            "the commit the ironbgpd image was built from is not one",
        );
        need(
            is_hex(&self.topology.topology_sha256, 64..=64)
                && is_hex(&self.topology.configuration_sha256, 64..=64),
            "the topology's hashes are not SHA-256",
        );
        bad
    }
}

impl Record {
    /// Reads a record, whole and valid.
    ///
    /// # Errors
    ///
    /// When a field is missing, unknown or of the wrong type, or the record
    /// contradicts itself: each problem, joined.
    pub fn read(text: &str) -> Result<Self, String> {
        let r: Self = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let bad = r.problems();
        if bad.is_empty() {
            Ok(r)
        } else {
            Err(bad.join("; "))
        }
    }

    /// Every way this record is invalid or incomplete.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut bad = self.identity.problems();
        if self.schema != SCHEMA {
            bad.push(format!("schema {:?}, not {SCHEMA:?}", self.schema));
        }
        if self.judged_by.trim().is_empty() {
            bad.push("no judging revision".into());
        }
        if !self.recorded.is_finite() || self.recorded < self.identity.started {
            bad.push("recorded before it started".into());
        }
        self.assertion_problems(&mut bad);
        for (name, m) in &self.measurements {
            let ordered = m.p50 <= m.p99 && m.p99 <= m.max && m.max.is_finite();
            if m.count == 0 || m.unit.is_empty() || !ordered {
                bad.push(format!("measurement {name} is not a distribution"));
            }
        }
        let mut paths = BTreeSet::new();
        for f in &self.files {
            if !paths.insert(f.path.as_str()) {
                bad.push(format!("{} is listed twice", f.path));
            }
            if !is_hex(&f.sha256, 64..=64) {
                bad.push(format!("{} has no SHA-256", f.path));
            }
        }
        for (node, i) in &self.images {
            if !is_image_id(&i.id) {
                bad.push(format!("the image ID of {node} is not a digest"));
            }
        }
        // A failed run may have broken before any of this was there.
        if self.passed {
            self.pass_problems(&mut bad);
        }
        bad
    }

    fn assertion_problems(&self, bad: &mut Vec<String>) {
        use AssertionOutcome as O;
        let i = &self.identity;
        let ids: BTreeSet<&str> = self.assertions.iter().map(|a| a.id.as_str()).collect();
        if ids.len() != self.assertions.len() {
            bad.push("an assertion is listed twice".into());
        }
        if i.catalogue_version == i.what.suite.catalogue_version() {
            let all = i.what.suite.assertions();
            for id in all.iter().filter(|id| !ids.contains(id.as_str())) {
                bad.push(format!("no result for assertion {id}"));
            }
            for id in ids.iter().filter(|id| !all.iter().any(|a| a == *id)) {
                bad.push(format!("assertion {id} is not in the catalogue"));
            }
        }
        for a in &self.assertions {
            let ok = match a.outcome {
                O::Pass => a.checked > 0 && a.failed == 0 && a.reason.is_none(),
                O::Fail => a.failed > 0 && a.failed <= a.checked && a.reason.is_some(),
                O::NotApplicable => a.checked == 0 && a.failed == 0 && a.reason.is_some(),
                O::NotRun => a.checked == 0 && a.failed == 0,
            };
            if !ok {
                bad.push(format!("assertion {} contradicts itself", a.id));
            }
        }
        let broken = self
            .assertions
            .iter()
            .any(|a| matches!(a.outcome, O::Fail | O::NotRun));
        if self.passed && (broken || self.interrupted.is_some()) {
            bad.push("passed, with a failed or missing assertion or an early end".into());
        }
        if !self.passed && !broken && self.interrupted.is_none() {
            bad.push("failed, and nothing says why".into());
        }
        if !self.assertions.iter().any(|a| a.outcome == O::Pass) && self.passed {
            bad.push("passed without an assertion".into());
        }
    }

    /// What a run that passed must have.
    fn pass_problems(&self, bad: &mut Vec<String>) {
        if self
            .implementation_version
            .as_ref()
            .is_none_or(|v| v.trim().is_empty())
        {
            bad.push("no version reported by the router".into());
        }
        for node in ["speaker", "router"] {
            if !self.images.contains_key(node) {
                bad.push(format!("no image of the {node}"));
            }
        }
        if let Some(i) = self.images.get("speaker")
            && i.id != self.identity.speaker.image_id
        {
            bad.push("the speaker ran another image than the one named".into());
        }
        if self.measurements.is_empty() && self.identity.what.suite != Suite::Judge {
            bad.push("no measurement".into());
        }
        for path in self.identity.what.suite.needs() {
            match self.files.iter().find(|f| f.path == *path) {
                None => bad.push(format!("no {path}")),
                Some(f) if f.bytes == 0 => bad.push(format!("{path} is empty")),
                Some(_) => {}
            }
        }
    }
}

/// The commit in a tag the recipes make: `<commit>[-dirty]-<time>`, with
/// anything after it.
fn built_from(image: &str) -> Option<Revision> {
    let (_, tag) = image.rsplit_once(':')?;
    let mut parts = tag.split('-').peekable();
    let commit = parts.next().filter(|c| is_hex(c, 7..=40))?;
    let dirty = parts.next_if_eq(&"dirty").is_some();
    let time = parts.next()?;
    (time.len() >= 9 && time.bytes().all(|b| b.is_ascii_digit())).then(|| Revision {
        commit: commit.to_owned(),
        dirty,
    })
}

/// One command's output, trimmed. An empty answer is an error.
async fn ask(program: &str, args: &[&str]) -> Result<String, String> {
    let o = run_ok(program, args, Duration::from_secs(60)).await?;
    let text = o.stdout.trim();
    if text.is_empty() {
        return Err(format!("{program} {} said nothing", args.join(" ")));
    }
    Ok(text.to_owned())
}

async fn containerlab_version() -> Result<String, String> {
    let text = ask("containerlab", &["version"]).await?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("version:"))
        .map(|v| v.trim().to_owned())
        .ok_or_else(|| format!("containerlab version: {text}"))
}

/// Everything a record says about a run before it starts.
///
/// # Errors
///
/// When any of it cannot be found out: such a run could not have a record.
pub async fn identify(
    repo: &Path,
    topology_file: &Path,
    speaker_image: &str,
    mut what: What,
) -> Result<Identity, String> {
    let at = repo.display().to_string();
    if let Value::Object(p) = &mut what.parameters {
        // Paths of this machine, and image names that may be the operator's.
        for k in ["repo", "lab_dir", "out", "speaker_image", "router_image"] {
            p.remove(k);
        }
    }
    let status = run_ok(
        "git",
        &["-C", &at, "status", "--porcelain"],
        Duration::from_secs(60),
    )
    .await?;
    let processors = ask("nproc", &["--all"]).await?;
    let id = Identity {
        started: now(),
        harness: Revision {
            commit: ask("git", &["-C", &at, "rev-parse", "HEAD"]).await?,
            dirty: !status.stdout.trim().is_empty(),
        },
        speaker: Speaker {
            image_id: ask(
                "docker",
                &["image", "inspect", "-f", "{{.Id}}", speaker_image],
            )
            .await?,
            built_from: built_from(speaker_image),
        },
        topology: topology(repo, topology_file)?,
        host: Host {
            architecture: ask("uname", &["-m"]).await?,
            kernel: ask("uname", &["-sr"]).await?,
            processors: processors.parse().map_err(|_| processors)?,
            containerlab: containerlab_version().await?,
            docker: ask("docker", &["version", "-f", "{{.Server.Version}}"]).await?,
        },
        catalogue_version: what.suite.catalogue_version(),
        what,
    };
    let bad = id.problems();
    if bad.is_empty() {
        Ok(id)
    } else {
        Err(format!(
            "this run could not have a record: {}",
            bad.join("; ")
        ))
    }
}

/// What `file`, a topology, and the directory it is in were.
fn topology(repo: &Path, file: &Path) -> Result<Topology, String> {
    let missing = || format!("no topology at {}", file.display());
    let lab_dir = file.parent().ok_or_else(missing)?;
    let file_name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(missing)?;
    let mut listing = String::new();
    let mut topology_sha256 = None;
    let common = lab_dir.join("../common");
    for (name, dir) in [("lab", lab_dir), ("common", common.as_path())] {
        if name == "common" && !dir.is_dir() {
            continue;
        }
        for f in hash_files(dir, &|p| {
            let markdown = Path::new(p).extension().is_some_and(|x| x == "md");
            !markdown && !p.contains("__pycache__")
        })? {
            if name == "lab" && f.path == file_name {
                topology_sha256 = Some(f.sha256.clone());
            }
            for part in [&f.sha256, "  ", name, "/", &f.path, "\n"] {
                listing.push_str(part);
            }
        }
    }
    let real = |p: &Path| {
        p.canonicalize()
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    Ok(Topology {
        directory: real(lab_dir)?
            .strip_prefix(real(repo)?)
            .ok()
            .map(|p| p.display().to_string()),
        topology_sha256: topology_sha256.ok_or_else(missing)?,
        configuration_sha256: sha256_of(&listing)?,
    })
}

/// `sha256sum`, or its equal on macOS, where only the tests run.
fn sha256sum() -> Command {
    if cfg!(target_os = "macos") {
        let mut c = Command::new("shasum");
        c.args(["-a", "256"]);
        c
    } else {
        Command::new("sha256sum")
    }
}

fn sha256_of(text: &str) -> Result<String, String> {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = sha256sum()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sha256sum: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("sha256sum: no stdin")?
        .write_all(text.as_bytes())
        .map_err(|e| format!("sha256sum: {e}"))?;
    let o = child
        .wait_with_output()
        .map_err(|e| format!("sha256sum: {e}"))?;
    let out = String::from_utf8_lossy(&o.stdout);
    out.split_whitespace()
        .next()
        .filter(|h| is_hex(h, 64..=64))
        .map(str::to_owned)
        .ok_or_else(|| "sha256sum gave no hash".into())
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, u64)>) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: name {}", dir.display(), n.display()))?;
        let path = format!("{rel}{name}");
        let meta = entry.metadata().map_err(err)?;
        if meta.is_dir() {
            walk(&entry.path(), &format!("{path}/"), out)?;
        } else if meta.is_file() {
            out.push((path, meta.len()));
        }
    }
    Ok(())
}

/// Every regular file under `dir` that `keep` keeps, hashed, by path.
///
/// # Errors
///
/// When one cannot be read: evidence nobody can read is not evidence.
pub fn hash_files(dir: &Path, keep: &dyn Fn(&str) -> bool) -> Result<Vec<File>, String> {
    let mut found = Vec::new();
    walk(dir, "", &mut found)?;
    found.retain(|(p, _)| keep(p));
    found.sort();
    let mut files = Vec::new();
    for some in found.chunks(500) {
        let o = sha256sum()
            .current_dir(dir)
            .arg("--")
            .args(some.iter().map(|(p, _)| p))
            .output()
            .map_err(|e| format!("sha256sum: {e}"))?;
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_owned());
        }
        let text = String::from_utf8_lossy(&o.stdout);
        let mut lines = text.lines();
        for (path, bytes) in some {
            let hash = lines
                .next()
                .and_then(|l| l.split_once("  "))
                .filter(|(_, p)| p == path)
                .map(|(h, _)| h.to_owned())
                .ok_or_else(|| format!("sha256sum: no hash of {path}"))?;
            files.push(File {
                path: path.clone(),
                bytes: *bytes,
                sha256: hash,
            });
        }
    }
    Ok(files)
}

/// The images of a deployed lab's nodes, as `images.json` holds them: node to
/// `<reference> <ID>`.
///
/// # Errors
///
/// When docker cannot say.
pub async fn node_images(lab: &Lab) -> Result<BTreeMap<String, String>, String> {
    let label = format!("label=containerlab={}", lab.name);
    let ids = ask("docker", &["ps", "-aq", "--filter", &label]).await?;
    let mut args = vec![
        "inspect",
        "-f",
        "{{index .Config.Labels \"clab-node-name\"}} {{.Config.Image}} {{.Image}}",
    ];
    args.extend(ids.split_whitespace());
    ask("docker", &args)
        .await?
        .lines()
        .map(|l| {
            l.split_once(' ')
                .map(|(node, image)| (node.to_owned(), image.to_owned()))
                .ok_or_else(|| format!("docker inspect: {l:?}"))
        })
        .collect()
}

/// The distribution of `values`, by nearest rank; none of none.
fn distribution(unit: &str, mut values: Vec<f64>) -> Option<Measurement> {
    values.sort_by(f64::total_cmp);
    let at = |hundredths: usize| {
        let rank = (values.len() * hundredths).div_ceil(100).max(1);
        values.get(rank - 1).copied()
    };
    Some(Measurement {
        unit: unit.to_owned(),
        count: values.len(),
        p50: at(50)?,
        p99: at(99)?,
        max: at(100)?,
    })
}

fn read_json(dir: &Path, rel: &str) -> Result<Value, String> {
    let text = std::fs::read_to_string(dir.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{rel}: {e}"))
}

fn rows<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    v[key]
        .as_array()
        .ok_or_else(|| format!("the verdict has no {key}"))
}

fn text(v: &Value, key: &str) -> Result<String, String> {
    v[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("a result has no {key}"))
}

/// What a run's own result says, whichever part of the lab wrote it.
struct Verdicts {
    passed: bool,
    interrupted: Option<String>,
    declared: Vec<String>,
    /// Assertion, and why it failed if it did; one per check.
    results: Vec<(String, Option<String>)>,
    measurements: BTreeMap<String, Measurement>,
}

/// `results.json` of the block lab and of the judge.
fn harness_verdicts(dir: &Path, suite: Suite) -> Result<Verdicts, String> {
    let v = read_json(dir, "results.json")?;
    let mut results = Vec::new();
    for r in rows(&v, "results")? {
        let failed = match r["outcome"].as_str() {
            Some("pass") => None,
            Some("fail") => Some(text(r, "reason")?),
            _ => return Err("results.json: a result without an outcome".into()),
        };
        results.push((text(r, "id")?, failed));
    }
    // Failures decided after the results, such as an unwritable file, are
    // only here.
    for f in rows(&v, "failures")? {
        if f["kind"] == "failed" {
            let id = text(&f["detail"], "id")?;
            if !results.iter().any(|(i, why)| *i == id && why.is_some()) {
                results.push((id, Some(text(&f["detail"], "reason")?)));
            }
        }
    }
    let mut measurements = BTreeMap::new();
    if suite == Suite::Block {
        let all = rows(&v, "measurements")?;
        for key in [
            "originate_rpc",
            "fib_block",
            "traffic_blocked_within",
            "withdraw_rpc",
            "fib_unblock",
            "traffic_restored_within",
        ] {
            let ms = all
                .iter()
                .filter_map(|m| m[key].as_f64())
                .map(|s| s * 1000.0)
                .collect();
            if let Some(d) = distribution("ms", ms) {
                measurements.insert(key.to_owned(), d);
            }
        }
    } else if let Ok(checks) = read_json(dir, "judge.json") {
        for c in checks.as_array().into_iter().flatten() {
            let d = &c["detail"];
            let ms = |k: &str| d[k].as_f64().map(|s| s * 1000.0);
            if let (Some(id), Some(count @ 1..), Some(p50), Some(p99), Some(max)) = (
                c["id"].as_str().and_then(|i| i.strip_prefix("judge.")),
                d["judged"].as_u64(),
                ms("p50_s"),
                ms("p99_s"),
                ms("max_s"),
            ) {
                measurements.insert(
                    id.to_owned(),
                    Measurement {
                        unit: "ms".into(),
                        count: usize::try_from(count).unwrap_or(usize::MAX),
                        p50,
                        p99,
                        max,
                    },
                );
            }
        }
    }
    Ok(Verdicts {
        passed: v["passed"].as_bool().ok_or("results.json: no verdict")?,
        interrupted: v["interrupted"].as_str().map(str::to_owned),
        declared: rows(&v, "declared")?
            .iter()
            .filter_map(|d| d.as_str().map(str::to_owned))
            .collect(),
        results,
        measurements,
    })
}

/// The soak's report: `report.json`, or a later judgement of the same run.
fn soak_verdicts(v: &Value) -> Result<Verdicts, String> {
    let mut results = Vec::new();
    for f in rows(v, "findings")? {
        let failed = f["problem"]
            .as_str()
            .map(|p| Ok::<_, String>(format!("{}: {p}", text(f, "what")?)))
            .transpose()?;
        results.push((text(f, "verdict")?, failed));
    }
    let mut measurements = BTreeMap::new();
    for l in rows(v, "latency")? {
        // The whole run's; the intervals stay in the report. A change that
        // never arrived makes a percentile infinite, which JSON has not.
        if let (true, Some(count @ 1..), Some(p50), Some(p99), Some(max)) = (
            l["cycles"].is_null(),
            l["changes"].as_u64(),
            l["p50_ms"].as_f64(),
            l["p99_ms"].as_f64(),
            l["worst_ms"].as_f64(),
        ) {
            measurements.insert(
                format!("latency.{}.{}", text(l, "during")?, text(l, "kind")?),
                Measurement {
                    unit: "ms".into(),
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    p50,
                    p99,
                    max,
                },
            );
        }
    }
    let cycles = rows(v, "cycles")?;
    for (key, unit) in [
        ("rest_rss", "bytes"),
        ("peak_rss", "bytes"),
        ("fds", "descriptors"),
        ("threads", "threads"),
        ("steady_cpu", "CPU seconds per second"),
    ] {
        let per_cycle = cycles.iter().filter_map(|c| c[key].as_f64()).collect();
        if let Some(d) = distribution(unit, per_cycle) {
            measurements.insert(format!("{key}.per_cycle"), d);
        }
    }
    let incomplete = v["incomplete"].as_bool().ok_or("the report has no end")?;
    Ok(Verdicts {
        passed: v["passed"].as_bool().ok_or("the report has no verdict")?,
        interrupted: incomplete.then(|| "the run did not get to its end".to_owned()),
        declared: Suite::Soak.assertions(),
        results,
        measurements,
    })
}

fn assertions(i: &Identity, v: &Verdicts) -> Vec<Assertion> {
    let mut ids = i.what.suite.assertions();
    // One that is in no catalogue must be seen, not dropped.
    for (id, _) in &v.results {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids.into_iter()
        .map(|id| {
            let mine: Vec<_> = v.results.iter().filter(|(r, _)| *r == id).collect();
            let failed: Vec<&String> = mine.iter().filter_map(|(_, why)| why.as_ref()).collect();
            let (outcome, reason) = match (failed.first(), mine.is_empty()) {
                (Some(why), _) => (AssertionOutcome::Fail, Some((*why).clone())),
                (None, false) => (AssertionOutcome::Pass, None),
                (None, true) if v.declared.contains(&id) => (AssertionOutcome::NotRun, None),
                (None, true) => (
                    AssertionOutcome::NotApplicable,
                    Some(not_applicable(
                        &id,
                        &i.what.scenario,
                        &i.what.implementation,
                    )),
                ),
            };
            Assertion {
                checked: mine.len(),
                failed: failed.len(),
                id,
                outcome,
                reason,
            }
        })
        .collect()
}

/// Makes the record of the finished run in `dir` from the files there.
/// `soak` is a judgement of a soak to use in place of its `report.json`.
///
/// # Errors
///
/// When something is missing, unreadable or invalid, with all that is.
pub fn build(dir: &Path, judged_by: &str, soak: Option<&Value>) -> Result<Record, String> {
    let identity: Identity = serde_json::from_value(read_json(dir, IDENTITY)?)
        .map_err(|e| format!("{IDENTITY}: {e}"))?;
    let v = match (identity.what.suite, soak) {
        (Suite::Soak, Some(report)) => soak_verdicts(report)?,
        (Suite::Soak, None) => soak_verdicts(&read_json(dir, "report.json")?)?,
        (suite, _) => harness_verdicts(dir, suite)?,
    };
    let mut images = BTreeMap::new();
    if dir.join(IMAGES).is_file() {
        let found: BTreeMap<String, String> = serde_json::from_value(read_json(dir, IMAGES)?)
            .map_err(|e| format!("{IMAGES}: {e}"))?;
        for (node, image) in found {
            let (reference, id) = image.rsplit_once(' ').unwrap_or(("", &image));
            let image = Image {
                reference: reference.contains("@sha256:").then(|| reference.to_owned()),
                id: id.to_owned(),
            };
            images.insert(node, image);
        }
    }
    let record = Record {
        schema: SCHEMA.into(),
        judged_by: judged_by.to_owned(),
        recorded: now(),
        implementation_version: std::fs::read_to_string(dir.join(ROUTER_VERSION))
            .ok()
            .map(|t| t.trim().to_owned()),
        images,
        passed: v.passed,
        interrupted: v.interrupted.clone(),
        assertions: assertions(&identity, &v),
        measurements: v.measurements,
        files: hash_files(dir, &|p| ![RECORD, RECORD_ERROR].contains(&p))?,
        identity,
    };
    // Reasons can quote a path of this machine.
    let mut text = serde_json::to_string(&record).map_err(|e| e.to_string())?;
    text = text.replace(&dir.display().to_string(), "RUN");
    if let Some(home) = std::env::var("HOME").ok().filter(|h| h.len() > 1) {
        text = text.replace(&home, "~");
    }
    Record::read(&text)
}

/// The revision of the checkout at `repo`, as [`Record::judged_by`] has it.
///
/// # Errors
///
/// When git cannot say.
pub async fn judging_revision(repo: &Path) -> Result<String, String> {
    ask(
        "git",
        &[
            "-C",
            &repo.display().to_string(),
            "describe",
            "--always",
            "--dirty",
            "--abbrev=40",
            "--exclude=*",
        ],
    )
    .await
}

/// Writes `record` to `path`, whole or not at all.
///
/// # Errors
///
/// When it cannot be written.
pub fn write(record: &Record, path: &Path) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(record).map_err(|e| e.to_string())?;
    let part = path.with_extension("part");
    std::fs::write(&part, text)
        .and_then(|()| std::fs::rename(&part, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The last step of every run: its record, valid, in its directory.
///
/// # Errors
///
/// When there is none, which fails the run. The reason is kept in
/// `record-error.txt`.
pub async fn finish(dir: &Path, repo: &Path) -> Result<Record, String> {
    let made = match judging_revision(repo).await {
        Ok(by) => build(dir, &by, None).and_then(|r| write(&r, &dir.join(RECORD)).map(|()| r)),
        Err(e) => Err(e),
    };
    made.map_err(|e| {
        let e = format!("no valid record of the run: {e}");
        let _ = std::fs::write(dir.join(RECORD_ERROR), &e);
        e
    })
}

#[cfg(test)]
#[path = "record_tests.rs"]
pub(crate) mod tests;
