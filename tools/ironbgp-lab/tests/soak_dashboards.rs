//! The soak dashboard's provisioned Grafana dashboards (`lab/soak/grafana/`)
//! are valid JSON, use the provisioned datasource, and the flow diagram's
//! canvas refers only to fields its own queries produce. Each of those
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

fn dashboards() -> Vec<(String, Value)> {
    let dir = soak().join("grafana/dashboards");
    let mut out: Vec<(String, Value)> = std::fs::read_dir(&dir)
        .unwrap()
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

/// The uid of the datasource `grafana/datasource.yml` provisions.
fn provisioned_datasource_uid() -> String {
    let yml = std::fs::read_to_string(soak().join("grafana/datasource.yml")).unwrap();
    let uids: Vec<&str> = yml
        .lines()
        .filter_map(|l| l.trim().strip_prefix("uid:"))
        .map(str::trim)
        .collect();
    assert_eq!(uids.len(), 1, "one datasource expected: {uids:?}");
    uids[0].to_owned()
}

fn panels(dash: &Value) -> Vec<&Value> {
    dash["panels"].as_array().unwrap().iter().collect()
}

#[test]
fn dashboards_parse_and_use_the_provisioned_datasource() {
    let uid = provisioned_datasource_uid();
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
