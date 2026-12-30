//! The provisioned Grafana dashboards, the soak's own (`lab/soak/grafana/`) and
//! those shipped for a deployment (`deploy/monitoring/grafana/`), are valid JSON, use the provisioned datasource, and query only metrics,
//! labels and label values that the source emits. The flow diagram's canvas
//! refers only to fields its own queries produce. Each of those
//! queries appears, verbatim, in `lab/soak/FLOW-DIAGRAM.md`'s mapping
//! table, so the document cannot drift from what the panel shows. That
//! Grafana renders the panels is checked in the lab itself (FLOW-DIAGRAM.md,
//! "How it was checked").

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

fn soak() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/soak")
}

/// The soak's own Grafana files, and those shipped for a deployment, which the
/// soak shows too.
const GRAFANA: [&str; 2] = ["grafana", SHIPPED];
const SHIPPED: &str = "../../deploy/monitoring/grafana";

fn dashboards() -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = GRAFANA
        .iter()
        .flat_map(|dir| std::fs::read_dir(soak().join(dir).join("dashboards")).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            let json = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{}: not JSON: {e}", p.display()));
            (p.file_name().unwrap().to_string_lossy().into_owned(), json)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The uid of the datasource that `grafana/datasource.yml` provisions.
fn provisioned_datasource_uid(grafana: &str) -> String {
    let yml = std::fs::read_to_string(soak().join(grafana).join("datasource.yml")).unwrap();
    let uids: Vec<&str> = yml
        .lines()
        .filter_map(|l| l.trim().strip_prefix("uid:"))
        .map(str::trim)
        .collect();
    assert_eq!(uids.len(), 1, "one datasource expected: {uids:?}");
    uids[0].to_owned()
}

/// Every panel, those of a collapsed row included.
fn panels(dash: &Value) -> Vec<&Value> {
    let mut all = Vec::new();
    for p in dash["panels"].as_array().unwrap() {
        all.push(p);
        all.extend(p["panels"].as_array().into_iter().flatten());
    }
    all
}

#[test]
fn dashboards_parse_and_use_the_provisioned_datasource() {
    let [uid, shipped] = GRAFANA.map(provisioned_datasource_uid);
    assert_eq!(
        uid, shipped,
        "the soak and a deployment show the same files"
    );
    let all = dashboards();
    assert!(all.iter().any(|(f, _)| f == "ironbgp-flow.json"), "{all:?}");
    let mut uids = BTreeSet::new();
    for (file, dash) in &all {
        let duid = dash["uid"]
            .as_str()
            .unwrap_or_else(|| panic!("{file}: no uid"));
        assert!(
            uids.insert(duid.to_owned()),
            "{file}: uid {duid} used twice"
        );
        assert_eq!(dash["editable"], false, "{file}: provisioned read-only");
        let mut ids = BTreeSet::new();
        for p in panels(dash) {
            let id = p["id"]
                .as_u64()
                .unwrap_or_else(|| panic!("{file}: panel without id"));
            assert!(ids.insert(id), "{file}: panel id {id} twice");
            for t in p["targets"].as_array().into_iter().flatten() {
                assert_eq!(
                    t["datasource"]["uid"].as_str(),
                    Some(uid.as_str()),
                    "{file}, panel {id}: {t}"
                );
                assert!(t["expr"].as_str().is_some_and(|e| !e.is_empty()), "{t}");
            }
        }
    }
}

/// Every string in `v`, at any depth.
fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

/// The dashboard uids `text` links to: Grafana's `/d/<uid>` path.
fn linked_uids(text: &str) -> Vec<String> {
    text.split("/d/")
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect()
        })
        .collect()
}

/// Every link to a dashboard, in the dashboards themselves (dashboard,
/// panel and data links, text panels) and in the soak's documents, names one
/// that is provisioned.
#[test]
fn links_to_dashboards_name_a_provisioned_one() {
    let all = dashboards();
    let uids: BTreeSet<&str> = all
        .iter()
        .map(|(_, d)| d["uid"].as_str().unwrap())
        .collect();
    let mut links = Vec::new();
    for (file, dash) in &all {
        let mut found = Vec::new();
        strings(dash, &mut found);
        for uid in found.into_iter().flat_map(linked_uids) {
            links.push((file.clone(), uid));
        }
    }
    assert!(!links.is_empty(), "the flow dashboard links to the other");
    for doc in ["FLOW-DIAGRAM.md", "README.md"] {
        let text = std::fs::read_to_string(soak().join(doc)).unwrap();
        links.extend(linked_uids(&text).into_iter().map(|u| (doc.to_owned(), u)));
    }
    let stale: Vec<_> = links
        .iter()
        .filter(|(_, uid)| !uids.contains(uid.as_str()))
        .collect();
    assert!(
        stale.is_empty(),
        "links to no dashboard of {uids:?}: {stale:?}"
    );
}

/// Beside a deployed daemon there is no lab: a dashboard shipped for it
/// queries only what the daemon and Prometheus have, and links only to
/// dashboards shipped with it.
#[test]
fn shipped_dashboards_need_nothing_of_the_lab() {
    let dir = soak().join(SHIPPED).join("dashboards");
    let shipped: Vec<_> = dashboards()
        .into_iter()
        .filter(|(file, _)| dir.join(file).exists())
        .collect();
    assert!(!shipped.is_empty());
    let uids: BTreeSet<&str> = shipped
        .iter()
        .map(|(_, d)| d["uid"].as_str().unwrap())
        .collect();
    for (file, dash) in &shipped {
        let mut text = Vec::new();
        strings(dash, &mut text);
        for s in text {
            assert!(
                !s.contains("ironbgp_lab_") && !s.contains("gnmic_"),
                "{file}: {s}"
            );
            assert!(
                linked_uids(s).iter().all(|to| uids.contains(to.as_str())),
                "{file} links to a dashboard that is not shipped: {s}"
            );
        }
    }
}

/// Every field name an element of `el` (and the elements inside it) reads,
/// and every connection's target name, with the element names seen.
fn walk(
    el: &Value,
    fields: &mut BTreeSet<String>,
    targets: &mut Vec<String>,
    names: &mut Vec<String>,
) {
    if let Some(n) = el["name"].as_str() {
        names.push(n.to_owned());
    }
    for path in [
        &el["background"]["color"]["field"],
        &el["border"]["color"]["field"],
        &el["config"]["text"]["field"],
        &el["config"]["color"]["field"],
    ] {
        if let Some(f) = path.as_str() {
            fields.insert(f.to_owned());
        }
    }
    for c in el["connections"].as_array().into_iter().flatten() {
        for path in [&c["color"]["field"], &c["size"]["field"]] {
            if let Some(f) = path.as_str() {
                fields.insert(f.to_owned());
            }
        }
        targets.push(c["targetName"].as_str().unwrap().to_owned());
    }
    for child in el["elements"].as_array().into_iter().flatten() {
        walk(child, fields, targets, names);
    }
}

/// The fields that colour a box or an arrow in `el` and below it.
fn colour_fields(el: &Value, out: &mut BTreeSet<String>) {
    let mut add = |v: &Value| {
        if let Some(f) = v.as_str() {
            out.insert(f.to_owned());
        }
    };
    add(&el["background"]["color"]["field"]);
    for c in el["connections"].as_array().into_iter().flatten() {
        add(&c["color"]["field"]);
    }
    for child in el["elements"].as_array().into_iter().flatten() {
        colour_fields(child, out);
    }
}

fn flow() -> Value {
    dashboards()
        .into_iter()
        .find(|(f, _)| f == "ironbgp-flow.json")
        .unwrap()
        .1
}

/// The canvas reads only fields its queries produce (a query's
/// `legendFormat` is its field's name), every query is read by some element,
/// and every arrow ends at an element that exists.
#[test]
fn the_flow_canvas_reads_only_its_own_queries() {
    let dash = flow();
    let canvas = panels(&dash)
        .into_iter()
        .find(|p| p["type"] == "canvas")
        .expect("a canvas panel");
    let mut keys = BTreeSet::new();
    for t in canvas["targets"].as_array().unwrap() {
        let key = t["legendFormat"].as_str().unwrap();
        assert!(keys.insert(key.to_owned()), "{key} twice");
        assert_eq!(t["refId"].as_str(), Some(key), "{t}");
        assert_eq!(
            t["instant"], true,
            "{key}: the canvas shows the latest value"
        );
    }
    let (mut fields, mut targets, mut names) = (BTreeSet::new(), vec![], vec![]);
    walk(
        &canvas["options"]["root"],
        &mut fields,
        &mut targets,
        &mut names,
    );
    let unknown: Vec<_> = fields.difference(&keys).collect();
    assert!(unknown.is_empty(), "fields no query produces: {unknown:?}");
    let unused: Vec<_> = keys.difference(&fields).collect();
    assert!(unused.is_empty(), "queries nothing shows: {unused:?}");
    let unique: BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "element names must be unique");
    for t in &targets {
        assert!(
            unique.contains(t),
            "an arrow ends at {t}, which is not an element"
        );
    }

    // A field that colours something has thresholds of its own; every
    // override names a query.
    let mut thresholds = BTreeMap::new();
    for o in canvas["fieldConfig"]["overrides"].as_array().unwrap() {
        let key = o["matcher"]["options"].as_str().unwrap();
        assert!(
            keys.contains(key),
            "override for {key}, which no query produces"
        );
        for p in o["properties"].as_array().unwrap() {
            if p["id"] == "thresholds" {
                thresholds.insert(key.to_owned(), p["value"]["steps"].clone());
            }
        }
    }
    let mut colouring = BTreeSet::new();
    colour_fields(&canvas["options"]["root"], &mut colouring);
    for f in &colouring {
        assert!(
            thresholds.contains_key(f),
            "{f} colours an element but has no thresholds"
        );
    }

    // A colour shows activity or saturation, never a signed change: the
    // change of a gauge that can fall (deriv, delta, idelta) is negative
    // while it falls, and would colour an active arrow as idle.
    let exprs: BTreeMap<&str, &str> = canvas["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["legendFormat"].as_str().unwrap(),
                t["expr"].as_str().unwrap(),
            )
        })
        .collect();
    for f in &colouring {
        let e = exprs[f.as_str()].replace(' ', "");
        if ["deriv(", "delta(", "idelta("]
            .iter()
            .any(|s| e.contains(s))
        {
            assert!(
                e.starts_with("abs("),
                "{f} colours an element from a signed change; colour by abs(): {e}"
            );
        }
    }
}

/// `FLOW-DIAGRAM.md`'s mapping table lists every query of the canvas, with
/// its exact query, and nothing else.
#[test]
fn flow_diagram_doc_lists_every_query_verbatim() {
    let doc = std::fs::read_to_string(soak().join("FLOW-DIAGRAM.md")).unwrap();
    let dash = flow();
    let canvas = panels(&dash)
        .into_iter()
        .find(|p| p["type"] == "canvas")
        .unwrap();
    // Rows of the mapping table: | `key` | element | `query` | colour |
    let mut documented = BTreeMap::new();
    let section = doc
        .split("\n## ")
        .find(|s| s.starts_with("Map of boxes and arrows"))
        .expect("a mapping section");
    for line in section.lines().filter(|l| l.starts_with("| `")) {
        let cells: Vec<&str> = line.split(" | ").collect();
        assert!(
            cells.len() >= 3,
            "a mapping row has key, element, query: {line}"
        );
        let key = cells[0].trim_start_matches("| ").trim_matches('`');
        let expr = cells[2].trim().trim_matches('`').replace("\\|", "|");
        assert!(
            documented.insert(key.to_owned(), expr).is_none(),
            "{key} listed twice"
        );
    }
    let mut seen = BTreeSet::new();
    for t in canvas["targets"].as_array().unwrap() {
        let key = t["legendFormat"].as_str().unwrap();
        let expr = t["expr"].as_str().unwrap();
        assert_eq!(
            documented.get(key).map(String::as_str),
            Some(expr),
            "FLOW-DIAGRAM.md must list `{key}` with its query"
        );
        seen.insert(key.to_owned());
    }
    let extra: Vec<_> = documented.keys().filter(|k| !seen.contains(*k)).collect();
    assert!(extra.is_empty(), "documented but not queried: {extra:?}");
}

/// What the source emits: each metric with its labels, and the text it was
/// read from. A metric is what a `counter!`, `gauge!` or `histogram!` call
/// names, so documentation that has gone stale does not count.
struct Emitted {
    metrics: BTreeMap<String, BTreeSet<String>>,
    /// The `kind`s of the state lock's timings: what the calls that take the
    /// lock name.
    lock_kinds: BTreeSet<String>,
    /// The lab's own exporters. They build their label sets at run time, so
    /// only the names can be read.
    lab: String,
}

impl Emitted {
    fn read() -> Self {
        let root = soak().join("../..");
        let mut daemon = String::new();
        shipped_source(&root.join("crates"), &mut daemon);
        let lab = [
            "lab/common/hosts/procmon.py",
            "tools/ironbgp-lab/src/exporter.rs",
            "tools/ironbgp-lab/src/live.rs",
        ]
        .map(|f| std::fs::read_to_string(root.join(f)).unwrap())
        .concat();
        let mut metrics: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (kind, suffixes) in [
            ("counter!(", &[""][..]),
            ("gauge!(", &[""]),
            ("histogram!(", &["_bucket", "_sum", "_count"]),
        ] {
            for call in daemon.split(kind).skip(1) {
                let args = in_parentheses(call);
                let name = args.split(',').next().unwrap().trim();
                let name = match name.strip_prefix('"') {
                    Some(literal) => literal.trim_end_matches('"'),
                    None => match constant(&daemon, name) {
                        Some(value) => value,
                        // A name passed as an argument. A dashboard that uses
                        // it fails here unless another call spells it out.
                        None => continue,
                    },
                };
                let mut labels: Vec<&str> = args.split("=>").collect();
                labels.pop(); // after the last `=>` is a value
                for suffix in suffixes {
                    let known = metrics.entry(format!("{name}{suffix}")).or_default();
                    known.extend(labels.iter().map(|before| {
                        let label = before.rsplit(',').next().unwrap();
                        label.trim().trim_matches('"').to_owned()
                    }));
                    if *suffix == "_bucket" {
                        known.insert("le".to_owned());
                    }
                }
            }
        }
        let mut lock_kinds = BTreeSet::new();
        for call in ["write_timed(", "read_timed(", "apply_in_holds("] {
            for call in daemon.split(call).skip(1) {
                if let Some(kind) = in_parentheses(call).split('"').nth(1) {
                    lock_kinds.insert(kind.to_owned());
                }
            }
        }
        Self {
            metrics,
            lock_kinds,
            lab,
        }
    }

    /// The values `metric` can have for `label`, or `None` if this check does
    /// not know them.
    fn values(&self, metric: &str, label: &str) -> Option<&BTreeSet<String>> {
        (metric.starts_with("ironbgpd_state_lock_") && label == "kind").then_some(&self.lock_kinds)
    }

    /// Whether the lab's exporters have `metric`, as a whole word.
    fn in_lab(&self, metric: &str) -> bool {
        metric.starts_with("ironbgp_lab_")
            && self
                .lab
                .split(|c: char| !is_name(c))
                .any(|word| word == metric)
    }
}

/// The Rust source under `dir` without its tests and comments.
fn shipped_source(dir: &Path, out: &mut String) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(name.as_str(), "tests" | "benches" | "examples" | "target") {
                shipped_source(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && !name.ends_with("tests.rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            // Up to the test module, if it is written out in the file: a
            // `mod name;` near the top has the shipped code after it.
            let inline_tests = text
                .match_indices("\n#[cfg(test)]\nmod ")
                .find(|(at, _)| text[at + 1..].lines().nth(1).unwrap().ends_with('{'));
            let shipped = &text[..inline_tests.map_or(text.len(), |(at, _)| at)];
            for line in shipped
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
            {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
}

/// `text` up to the parenthesis that closes the one before it.
fn in_parentheses(text: &str) -> &str {
    let mut depth = 1;
    let end = text.find(|c| {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        depth == 0
    });
    &text[..end.expect("a closing parenthesis")]
}

/// The value of the string constant `name`.
fn constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = source.split_once(&format!("const {name}: &str = \""))?;
    rest.split('"').next()
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The parts of a `PromQL` query that name something.
#[derive(Default)]
struct Query {
    metrics: Vec<String>,
    /// (metric, label, value) of each matcher.
    matchers: Vec<(String, String, String)>,
    /// The labels of `by (...)` and the like.
    grouped: BTreeSet<String>,
    aggregated: bool,
}

fn parse(expr: &str) -> Query {
    let mut query = Query::default();
    let mut rest = expr;
    while let Some(c) = rest.chars().next() {
        if c == '[' {
            rest = rest.split_once(']').unwrap().1;
        } else if c == '{' {
            let (matchers, after) = rest[1..].split_once('}').unwrap();
            let metric = query.metrics.last().expect("a metric before {").clone();
            // No value used here holds a quote or a brace.
            let parts: Vec<&str> = matchers.split('"').collect();
            for [before, value] in parts.as_chunks::<2>().0 {
                let label = before.trim_matches(|c| !is_name(c));
                query
                    .matchers
                    .push((metric.clone(), label.to_owned(), (*value).to_owned()));
            }
            rest = after;
        } else if is_name(c) {
            let end = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
            let (word, after) = rest.split_at(end);
            rest = after;
            let argument = after.trim_start().strip_prefix('(');
            match (word, argument) {
                ("by" | "on" | "ignoring" | "group_left" | "group_right", Some(list)) => {
                    let list = in_parentheses(list);
                    query
                        .grouped
                        .extend(list.split(',').map(|l| l.trim().to_owned()));
                    rest = &after.trim_start()[list.len() + 2..];
                }
                ("sum" | "max" | "min" | "avg" | "count", _) => query.aggregated = true,
                ("and" | "or" | "unless" | "bool", _) | (_, Some(_)) => {}
                _ if c.is_ascii_digit() => {}
                _ => query.metrics.push(word.to_owned()),
            }
        } else {
            rest = &rest[c.len_utf8()..];
        }
    }
    query
}

/// What is wrong with a query and its legend.
fn faults(emitted: &Emitted, expr: &str, legend: &str) -> Vec<String> {
    let query = parse(expr);
    let mut faults = Vec::new();
    // Prometheus's scrape configuration adds these to every series.
    let mut carried = BTreeSet::from(["job", "instance", "node"]);
    let mut readable = true;
    if query.metrics.is_empty() {
        faults.push("no metric".to_owned());
    }
    for metric in &query.metrics {
        if let Some(labels) = emitted.metrics.get(metric) {
            carried.extend(labels.iter().map(String::as_str));
        } else if emitted.in_lab(metric) {
            readable = false;
        } else if metric.starts_with("gnmic_") {
            // The router's figures in the flow diagram, from a lab that is
            // retired: FLOW-DIAGRAM.md says that they stay empty.
            readable = false;
        } else if !matches!(metric.as_str(), "up" | "scrape_duration_seconds") {
            faults.push(format!("nothing emits {metric}"));
            readable = false;
        }
    }
    for (metric, label, value) in &query.matchers {
        let Some(labels) = emitted.metrics.get(metric) else {
            continue;
        };
        if !labels.contains(label) {
            faults.push(format!("{metric} has no label {label}"));
            continue;
        }
        if label == "le" {
            continue;
        }
        // Not guessed from the rest of the source: a value that some other
        // label has would pass, and leave the panel empty.
        let Some(known) = emitted.values(metric, label) else {
            faults.push(format!("add the values of {metric}'s {label} to `values`"));
            continue;
        };
        for one in value.split('|') {
            let found = match one.strip_suffix(".*") {
                Some(start) => known.iter().any(|k| k.starts_with(start)),
                None => known.contains(one),
            };
            if !found {
                faults.push(format!("{metric} never has {label}=\"{one}\""));
            }
        }
    }
    for label in &query.grouped {
        if readable && !carried.contains(label.as_str()) {
            faults.push(format!("grouped by {label}, which no metric here has"));
        }
    }
    for label in legend.split("{{").skip(1) {
        let label = label.split("}}").next().unwrap().trim();
        let shown = if query.aggregated {
            query.grouped.contains(label)
        } else {
            !readable || carried.contains(label)
        };
        if !shown {
            faults.push(format!("the legend's {label} is not in the result"));
        }
    }
    faults
}

/// A renamed metric or label leaves an empty panel, which looks like one with
/// nothing to report.
#[test]
fn queries_use_only_metrics_and_labels_the_source_emits() {
    let emitted = Emitted::read();
    let mut wrong = Vec::new();
    for (file, dash) in &dashboards() {
        for p in panels(dash) {
            for t in p["targets"].as_array().into_iter().flatten() {
                let expr = t["expr"].as_str().unwrap();
                let legend = t["legendFormat"].as_str().unwrap_or_default();
                for fault in faults(&emitted, expr, legend) {
                    wrong.push(format!("{file}, panel {}: {fault}: {expr}", p["id"]));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The check above finds each kind of mistake, and passes the correct query.
#[test]
fn the_query_check_finds_each_kind_of_mistake() {
    let emitted = Emitted::read();
    for (expr, legend, fault) in [
        ("ironbgpd_bgp_session_up", "{{peer}}", None),
        ("ironbgpd_bgp_sessions_up", "", Some("nothing emits")),
        ("ironbgp_lab_host_loads", "", Some("nothing emits")),
        // A histogram has no series of its bare name.
        (
            "ironbgpd_state_lock_wait_seconds",
            "",
            Some("nothing emits"),
        ),
        (
            "ironbgpd_bgp_session_up{afi=\"ipv4\"}",
            "",
            Some("has no label afi"),
        ),
        (
            "rate(ironbgpd_state_lock_wait_seconds_count{kind=~\"event_batch|no_such_kind\"}[5s])",
            "",
            Some("never has kind=\"no_such_kind\""),
        ),
        // A value that only another metric's label has.
        (
            "ironbgpd_state_lock_wait_seconds_count{kind=\"ipv4\"}",
            "",
            Some("never has kind=\"ipv4\""),
        ),
        (
            "ironbgpd_state_lock_wait_seconds_count{kind=~\"no_such.*\"}",
            "",
            Some("never has kind=\"no_such.*\""),
        ),
        (
            "ironbgpd_bgp_session_up{peer=\"ipv4\"}",
            "",
            Some("add the values of"),
        ),
        (
            "sum by (reason) (ironbgpd_bgp_session_up)",
            "",
            Some("grouped by reason"),
        ),
        (
            "ironbgpd_bgp_session_up",
            "{{afi}}",
            Some("legend's afi is not"),
        ),
        (
            "sum(ironbgpd_bgp_session_up)",
            "{{peer}}",
            Some("legend's peer is not"),
        ),
    ] {
        let found = faults(&emitted, expr, legend);
        match fault {
            None => assert!(found.is_empty(), "{expr}: {found:?}"),
            Some(fault) => assert!(
                found.len() == 1 && found[0].contains(fault),
                "{expr}: {found:?}"
            ),
        }
    }
}
