//! Issue #438: every table refuses a key it does not define, so every example
//! configuration in the repository must still load, and a misspelt key in any
//! table must be refused, naming the key, its table and its line.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::*;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_owned()
}

/// Every table kind a configuration file can hold, each with one key the
/// table defines. The issue's own example is the `[[peers]]` row.
const TABLES: &[(&str, &str, &str)] = &[
    // (table as an error names it, a minimal file with the table, a key it defines)
    ("the top level", "", "daemon"),
    ("[daemon]", "[daemon]\n", "hold_time"),
    ("[daemon.management]", "[daemon.management]\n", "reflection"),
    (
        "[daemon.management.tls]",
        "[daemon.management.tls]\ncertificate = \"c\"\nprivate_key = \"k\"\nclient_ca = \"ca\"\n",
        "read_clients",
    ),
    (
        "[daemon.rpki]",
        "[daemon.rpki]\nhost = \"127.0.0.1\"\nreject_invalid = false\n",
        "port",
    ),
    (
        "[[peers]]",
        "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n",
        "max_prefixes_v4",
    ),
    (
        "[[bmp_station]]",
        "[[bmp_station]]\naddress = \"192.0.2.10\"\n",
        "port",
    ),
];

/// A file with `table`, whose last line is `line`, under a valid `[daemon]`.
fn file_with(table: &str, line: &str) -> String {
    let daemon = "[daemon]\nlocal_as = 65002\nbgp_id = \"10.0.0.2\"\n";
    if table.starts_with("[daemon]") {
        format!("{daemon}{line}\n")
    } else if table.is_empty() {
        // A top-level key must come before any table header.
        format!("{line}\n{daemon}")
    } else {
        format!("{daemon}{table}{line}\n")
    }
}

/// A misspelling of a key each table defines is refused when the file is
/// read, by name, with its table and line. Before #438 only the two
/// management tables refused one; `[daemon]`, `[[peers]]`, `[daemon.rpki]`
/// and the top level read the file as if the key were absent, so a
/// `max_prefix` left the peer without a limit.
#[test]
fn a_misspelt_key_in_any_table_is_refused_with_its_table_and_line() {
    for &(name, table, key) in TABLES {
        // The correct spelling is a key the table defines…
        if !table.is_empty() {
            let value = match key {
                "read_clients" => "[]",
                "reflection" => "true",
                _ => "10",
            };
            let text = file_with(table, &format!("{key} = {value}"));
            toml::from_str::<Config>(&text)
                .unwrap_or_else(|e| panic!("{name}: {}", describe_toml_error(&e, Some(&text))));
        }
        // …and one letter off it is not.
        let typo = &key[..key.len() - 1];
        let text = file_with(table, &format!("{typo} = 10"));
        let err = toml::from_str::<Config>(&text)
            .err()
            .unwrap_or_else(|| panic!("{name}: `{typo}` was accepted"));
        let shown = describe_toml_error(&err, Some(&text));
        let line = text.lines().position(|l| l.starts_with(typo)).unwrap() + 1;
        let want = format!("unknown field `{typo}` in {name}");
        assert!(shown.starts_with(&want), "{name}: {shown}");
        assert!(
            shown.ends_with(&format!("(line {line})")),
            "{name}: {shown}"
        );
    }
}

/// The issue's reproduction: both typos are refused (the first one found is
/// reported, as for any other decoding error).
#[test]
fn the_issue_438_reproduction_is_refused() {
    let text = "[daemon]\nlocal_as = 65002\nhold_tme = 30\nbgp_id = \"10.0.0.2\"\n\n\
                [[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n\
                import_default = \"accept\"\nexport_default = \"accept\"\nmax_prefixes = 10\n";
    let err = toml::from_str::<Config>(text)
        .err()
        .expect("must be refused");
    let shown = describe_toml_error(&err, Some(text));
    assert!(
        shown.starts_with("unknown field `hold_tme` in [daemon]"),
        "{shown}"
    );
    assert!(shown.ends_with("(line 3)"), "{shown}");

    let text = text.replace("hold_tme", "hold_time");
    let err = toml::from_str::<Config>(&text)
        .err()
        .expect("must be refused");
    let shown = describe_toml_error(&err, Some(&text));
    assert!(
        shown.starts_with("unknown field `max_prefixes` in [[peers]]"),
        "{shown}"
    );
    assert!(shown.ends_with("(line 11)"), "{shown}");
}

/// A key in an inline table or a dotted key is under no header of its own.
/// The table is read from the document's structure, not from the last
/// header, so it is still named: `[daemon.management]`, not `[daemon]`.
#[test]
fn an_unknown_key_in_an_inline_table_or_dotted_key_names_its_own_table() {
    for line in [
        "management = { adress = \"127.0.0.1\" }",
        "management.adress = \"127.0.0.1\"",
    ] {
        let text = file_with("[daemon]", line);
        let err = toml::from_str::<Config>(&text)
            .err()
            .expect("must be refused");
        let shown = describe_toml_error(&err, Some(&text));
        assert!(
            shown.starts_with("unknown field `adress` in [daemon.management], "),
            "{shown}"
        );
        assert!(shown.ends_with("(line 4)"), "{shown}");
    }
}

/// The name printed comes only from `KNOWN_TABLES`: a key in any other table,
/// a text that does not parse, or an offset at no key gives no table.
#[test]
fn a_table_outside_the_known_list_is_never_named() {
    let message = "unknown field `x`, expected `y`";
    let text = "[secret-table]\nx = 1\n";
    let at_x = text.find("x =").unwrap();
    assert_eq!(unknown_key_table(message, text, at_x), None);
    // The same key in a known table is named.
    let known = "[daemon]\nx = 1\n";
    assert_eq!(
        unknown_key_table(message, known, known.find("x =").unwrap()),
        Some(("unknown field `x`", ", expected `y`", "[daemon]"))
    );
    // Not TOML, or no key there (inside a value).
    assert_eq!(unknown_key_table(message, "[daemon\nx = 1\n", 9), None);
    let in_value = "[daemon]\ny = \"x\"\n";
    assert_eq!(
        unknown_key_table(message, in_value, in_value.find("x\"").unwrap()),
        None
    );
    // Through `describe_toml_error`: the line, and no table.
    let err = toml::from_str::<toml::Table>("a = 1\na = 2\n").unwrap_err();
    assert!(!describe_toml_error(&err, Some("a = 1\na = 2\n")).contains(" in ["));
}

/// PR #441 review: the table an unknown key is in must come from the TOML
/// structure, never from the text. A line inside a string that looks like a
/// table header (`[hunter2-secret]` in a multiline `md5_password`) is part of
/// the value, and copying it into the message printed the password.
#[test]
fn a_header_shaped_line_inside_a_string_is_never_named_as_the_table() {
    let peer = "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n";
    let values = [
        // A multiline basic string, the review's own example…
        "md5_password = \"\"\"\n[hunter2-secret]\n\"\"\"",
        // …a multiline literal string…
        "md5_password = '''\n[hunter2-secret]\n'''",
        // …and a single-line one.
        "md5_password = \"[hunter2-secret]\"",
    ];
    for value in values {
        let text = file_with(peer, &format!("{value}\nmax_prefix = 10"));
        let err = toml::from_str::<Config>(&text)
            .err()
            .expect("must be refused");
        let shown = describe_toml_error(&err, Some(&text));
        assert!(!shown.contains("hunter2"), "secret in: {shown}");
        assert!(
            shown.starts_with("unknown field `max_prefix` in [[peers]], "),
            "{shown}"
        );
        let line = text.lines().position(|l| l == "max_prefix = 10").unwrap() + 1;
        assert!(shown.ends_with(&format!("(line {line})")), "{shown}");
    }

    // A header-shaped string under `[daemon]`, with the unknown key in the
    // same table: still `[daemon]`, not the string.
    let text = file_with(
        "[daemon]",
        "shutdown_message = '''\n[daemon.rpki]\n'''\nhold_tme = 30",
    );
    let err = toml::from_str::<Config>(&text)
        .err()
        .expect("must be refused");
    let shown = describe_toml_error(&err, Some(&text));
    assert!(
        shown.starts_with("unknown field `hold_tme` in [daemon], "),
        "{shown}"
    );
}

/// An unknown key's name is shown, never a value: a misspelt `md5_password`
/// keeps its secret.
#[test]
fn an_unknown_key_does_not_reveal_its_value() {
    let text = file_with(
        "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n",
        "md5_pasword = \"hunter2-secret\"",
    );
    let err = toml::from_str::<Config>(&text)
        .err()
        .expect("must be refused");
    let shown = describe_toml_error(&err, Some(&text));
    assert!(shown.contains("`md5_pasword` in [[peers]]"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
}

// ── Every example in the repository ──────────────────────────────────────────

/// Gives a fragment the keys a [`Config`] requires that it leaves out, so
/// that a documentation snippet showing one setting is checked for its key
/// names alone.
fn complete(document: &mut toml::Table) {
    fn set(table: &mut toml::Table, key: &str, value: toml::Value) {
        table.entry(key).or_insert(value);
    }
    fn s(v: &str) -> toml::Value {
        toml::Value::String(v.to_owned())
    }
    let daemon = document
        .entry("daemon")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let toml::Value::Table(daemon) = daemon {
        set(daemon, "local_as", toml::Value::Integer(65002));
        set(daemon, "bgp_id", s("192.0.2.2"));
        if let Some(toml::Value::Table(rpki)) = daemon.get_mut("rpki") {
            set(rpki, "host", s("127.0.0.1"));
        }
        if let Some(toml::Value::Table(management)) = daemon.get_mut("management")
            && let Some(toml::Value::Table(tls)) = management.get_mut("tls")
        {
            for key in ["certificate", "private_key", "client_ca"] {
                set(tls, key, s("x.pem"));
            }
        }
    }
    if let Some(toml::Value::Array(peers)) = document.get_mut("peers") {
        for peer in peers {
            if let toml::Value::Table(peer) = peer {
                set(peer, "address", s("192.0.2.1"));
                set(peer, "remote_as", toml::Value::Integer(65001));
            }
        }
    }
}

/// Reads `text`, a whole configuration or a fragment of one, as a [`Config`].
fn loads(text: &str) -> Result<(), String> {
    let mut document: toml::Table = toml::from_str(text).map_err(|e| e.message().to_owned())?;
    complete(&mut document);
    toml::Value::Table(document)
        .try_into::<Config>()
        .map(drop)
        .map_err(|e| e.message().to_owned())
}

/// The fenced ```` ```toml ```` blocks of `text`, with the line each starts
/// on, that hold a `[daemon]` or `[[peers]]` table. In a Rust file only doc
/// comments are read.
fn toml_blocks(text: &str, rust: bool) -> Vec<(usize, String)> {
    let strip = |line: &str| -> Option<String> {
        if !rust {
            return Some(line.to_owned());
        }
        let t = line.trim_start();
        let rest = t.strip_prefix("///").or_else(|| t.strip_prefix("//!"))?;
        Some(rest.strip_prefix(' ').unwrap_or(rest).to_owned())
    };
    let mut blocks = vec![];
    let mut open: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        let Some(line) = strip(line) else {
            open = None;
            continue;
        };
        let fence = line.trim();
        match &mut open {
            None if fence == "```toml" => open = Some((index + 2, String::new())),
            None => {}
            Some(_) if fence.starts_with("```") => {
                let (start, body) = open.take().unwrap();
                let is_config = body.lines().any(|l| {
                    let l = l.trim_start();
                    l.starts_with("[daemon") || l.starts_with("[[peers]]")
                });
                if is_config {
                    blocks.push((start, body));
                }
            }
            Some((_, body)) => {
                body.push_str(&line);
                body.push('\n');
            }
        }
    }
    blocks
}

/// Every ironbgpd configuration in the repository loads: the sample
/// `config.toml`, the e2e and soak fixtures, and every TOML example in the
/// documentation and in `config.rs`'s own doc comments. Only files that
/// describe the current format are read: `CHANGELOG.md` records what was,
/// and the sidecar's documents (`PERSISTENCE.md`,
/// `persistence/format.rs`) describe another file.
#[test]
fn every_example_configuration_in_the_repository_loads() {
    let root = repository();
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let mut checked = 0;
    let mut failures = vec![];

    for path in [
        "config.toml",
        "tools/ironbgp-e2e/fixtures/ironbgpd.toml",
        "tools/ironbgp-e2e/fixtures/mrt-ironbgpd.toml",
    ] {
        let text = read(path);
        // The whole file, with its line numbers on failure.
        if let Err(e) = toml::from_str::<Config>(&text) {
            failures.push(format!("{path}: {}", describe_toml_error(&e, Some(&text))));
        }
        checked += 1;
    }

    // Soak fixtures carry the daemon's configuration with its ports left out.
    let soak = root.join("tools/ironbgp-loadtest/fixtures");
    let mut fixtures: Vec<_> = std::fs::read_dir(&soak)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    fixtures.sort();
    assert!(
        !fixtures.is_empty(),
        "no soak fixtures in {}",
        soak.display()
    );
    for path in fixtures {
        let fixture: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let Some(toml::Value::String(template)) = fixture.get("daemon_config") else {
            panic!("{}: no daemon_config", path.display());
        };
        let mut text = template.clone();
        for port in [
            "bgp_port",
            "grpc_port",
            "metrics_port",
            "health_port",
            "rtr_port",
        ] {
            text = text.replace(&format!("{{{port}}}"), "1179");
        }
        if let Err(e) = toml::from_str::<Config>(&text) {
            failures.push(format!(
                "{}: {}",
                path.display(),
                describe_toml_error(&e, Some(&text))
            ));
        }
        checked += 1;
    }

    for path in [
        "README.md",
        "ARCHITECTURE.md",
        "crates/ironbgpd/README.md",
        "crates/ironbgpd/tests/fib_table_next_hop/README.md",
        "crates/ironbgpd/src/config.rs",
        "docs/src/operator-guide.md",
        "docs/src/deploy/configuration.md",
        "docs/src/deploy/graceful-restart.md",
        "docs/src/deploy/send-rate-limit.md",
        "docs/src/deploy/pilot.md",
    ] {
        let blocks = toml_blocks(
            &read(path),
            Path::new(path).extension().is_some_and(|x| x == "rs"),
        );
        for (line, block) in blocks {
            if let Err(e) = loads(&block) {
                failures.push(format!("{path}:{line}: {e}"));
            }
            checked += 1;
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // config.rs alone has dozens; a parser that found none would pass empty.
    assert!(checked > 50, "only {checked} examples found");
}

/// The Ansible playbook installs the service the operator's guide shows.
#[test]
fn the_playbooks_service_is_the_guides() {
    let read = |path: &str| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let guide = read("docs/src/operator-guide.md");
    let shown = guide
        .split("```ini\n")
        .filter_map(|block| block.split("```").next())
        .find(|block| block.starts_with("# /etc/systemd/system/ironbgpd.service\n"))
        .expect("the guide shows the service");
    assert_eq!(
        read("deploy/ansible/roles/ironbgp/files/ironbgpd.service"),
        shown
    );
    // The playbook checks a configuration under the service's restrictions.
    let vars = read("deploy/ansible/roles/ironbgp/vars/main.yml");
    let of_the_check: BTreeSet<_> = vars
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- --property="))
        .map(str::to_owned)
        .collect();
    let of_the_service: BTreeSet<_> = shown
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| {
            ["User", "Group", "NoNewPrivileges", "ReadWritePaths"].contains(key)
                || key.starts_with("Protect")
                || key.starts_with("Private")
        })
        .flat_map(|(key, values)| values.split(' ').map(move |v| format!("{key}={v}")))
        .collect();
    assert_eq!(of_the_check, of_the_service);
}

/// The settings the Graceful Restart warnings of a whole configuration name.
fn graceful_restart_warnings(text: &str) -> Vec<String> {
    let config: Config = toml::from_str(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    let report = config.validate();
    assert!(report.is_valid(), "{report}");
    report
        .warnings()
        .filter(|w| w.message.contains("docs/src/deploy/graceful-restart.md"))
        .map(|w| w.subject.to_string())
        .collect()
}

/// The set-up page and the operator's guide say that `ironbgpd check` has
/// nothing to report about their configurations.
#[test]
fn the_recommended_graceful_restart_configurations_give_no_warning() {
    for path in [
        "docs/src/deploy/graceful-restart.md",
        "docs/src/operator-guide.md",
    ] {
        let text = std::fs::read_to_string(repository().join(path)).unwrap();
        let whole: Vec<_> = toml_blocks(&text, false)
            .into_iter()
            .filter(|(_, b)| b.contains("[daemon]") && b.contains("[[peers]]"))
            .collect();
        assert_eq!(whole.len(), 1, "{path}");
        let config: Config = toml::from_str(&whole[0].1).unwrap();
        assert!(config.daemon.graceful_restart_time > 0, "{path}");
        let report = config.validate();
        assert_eq!(report.issues().count(), 0, "{path}: {report}");
    }
}

/// What `check` says of Graceful Restart for every lab's speaker, so that a
/// new warning on one is a decision. The labs without Graceful Restart
/// originate only, and the router drops their routes at a stop: the warning is
/// right, and measuring that is what they are for. `ironbgpd-gr.toml` is the
/// tutorials' starting point, before `retain`.
#[test]
fn the_lab_configurations_give_the_graceful_restart_warnings_they_should() {
    const OFF: &[&str] = &["[daemon] graceful_restart_time"];
    let root = repository().join("lab");
    let mut seen = 0;
    for lab in std::fs::read_dir(&root).unwrap() {
        let Ok(files) = std::fs::read_dir(lab.unwrap().path().join("speaker")) else {
            continue;
        };
        for path in files.map(|f| f.unwrap().path()) {
            if path.extension().is_none_or(|x| x != "toml") {
                continue;
            }
            let name = path.strip_prefix(&root).unwrap().to_str().unwrap();
            let expected = match name {
                "soak/speaker/ironbgpd.toml" => &[][..],
                "common/speaker/ironbgpd-gr.toml" => &[
                    "[daemon] shutdown_mode",
                    "[daemon] forwarding_state_after_crash",
                ],
                _ => OFF,
            };
            // The soak's runner fills the limit in.
            let text = std::fs::read_to_string(&path)
                .unwrap()
                .replace("@MAX_ROUTES_V4@", "1000");
            assert_eq!(graceful_restart_warnings(&text), expected, "{name}");
            seen += 1;
        }
    }
    assert!(seen >= 10, "only {seen} lab configurations found");
}

/// The block reader finds a fenced example and the line it starts on, and
/// [`loads`] refuses an unknown key in one: without both, the test above
/// could pass on nothing.
#[test]
fn the_example_reader_finds_and_refuses_a_bad_example() {
    let doc = "text\n```toml\n[[peers]]\nmax_prefixes = 5\n```\n";
    let blocks = toml_blocks(doc, false);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].0, 3);
    assert!(loads(&blocks[0].1).unwrap_err().contains("max_prefixes"));

    let rust = "/// ```toml\n/// [daemon]\n/// hold_tme = 3\n/// ```\nfn f() {}\n";
    let blocks = toml_blocks(rust, true);
    assert_eq!(blocks.len(), 1);
    assert!(loads(&blocks[0].1).unwrap_err().contains("hold_tme"));
}
