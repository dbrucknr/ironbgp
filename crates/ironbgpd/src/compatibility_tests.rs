//! What ADR-116 promises across versions, for the configuration file and the
//! management API, against the committed files in `tests/formats/`. The files
//! the daemon writes itself are tested beside their code: the sidecar
//! (`persistence/format_tests.rs`), the FIB journal (`fib/journal.rs`), the
//! planned-restart record and the restart marker.
//!
//! **These files record what a release wrote or accepted.** When one of these
//! tests fails, the change breaks a deployed version: change the code, not the
//! file. A file is added to, never edited, except as "Changing a format" in
//! `PERSISTENCE.md` says.

use std::{collections::BTreeSet, fmt::Write as _, path::Path};

use prost::Message as _;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorSet,
    ServiceDescriptorProto,
    field_descriptor_proto::{Label, Type},
};

use crate::config::{self, Config};

// ── The configuration file ────────────────────────────────────────────────────

/// Every key, each with a value that is not its default.
const EVERY_KEY: &str = include_str!("../tests/formats/config-every-key.toml");

fn parse(text: &str) -> Config {
    toml::from_str(text)
        .unwrap_or_else(|e| panic!("{}", config::describe_toml_error(&e, Some(text))))
}

/// The keys of each table, by the table's name. The peers count as one table.
fn keys(text: &str) -> Vec<(&'static str, BTreeSet<String>)> {
    let document: toml::Table = toml::from_str(text).unwrap();
    let table = |t: &toml::Value| t.as_table().unwrap().keys().cloned().collect();
    let daemon = &document["daemon"];
    vec![
        ("", document.keys().cloned().collect()),
        ("[daemon]", table(daemon)),
        ("[daemon.management]", table(&daemon["management"])),
        (
            "[daemon.management.tls]",
            table(&daemon["management"]["tls"]),
        ),
        ("[daemon.rpki]", table(&daemon["rpki"])),
        (
            "[[peers]]",
            document["peers"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|peer| peer.as_table().unwrap().keys().cloned())
                .collect(),
        ),
    ]
}

/// A key that a release accepted is still accepted, with a value it accepted:
/// a removed or renamed key, or a changed type, fails here.
#[test]
fn every_configuration_key_is_still_read() {
    let cfg = parse(EVERY_KEY);
    assert_eq!(cfg.validate().refusal(), None);

    let d = &cfg.daemon;
    assert_eq!(
        (d.local_as, d.bgp_id.to_string()),
        (64500, "192.0.2.10".into())
    );
    assert_eq!((d.hold_time, d.grpc_port, d.bgp_port), (60, 50052, 1179));
    assert_eq!((d.metrics_port, d.health_port), (Some(9179), Some(9180)));
    assert_eq!(d.metrics_address.to_string(), "127.0.0.2");
    assert_eq!(d.health_address.to_string(), "127.0.0.3");
    assert_eq!(d.local_ipv6.unwrap().to_string(), "2001:db8::10");
    assert_eq!((d.cluster_id, d.confederation_id), (Some(7), Some(64999)));
    assert_eq!((d.fib_required, d.fib_install), (false, false));
    assert_eq!(
        (d.fib_table, d.next_hop_table, d.fib_metric),
        (100, Some(254), 30)
    );
    assert_eq!(d.fib_journal.as_deref(), Some(Path::new("/run/i/journal")));
    assert_eq!(
        (
            d.graceful_restart_time,
            d.selection_deferral_time,
            d.replay_timeout
        ),
        (120, 5, 60)
    );
    assert!(d.restarting && d.forwarding_state_after_restart);
    assert_eq!(
        d.restart_marker.as_deref(),
        Some(Path::new("/var/lib/i/marker"))
    );
    assert_eq!(
        d.planned_restart_record.as_deref(),
        Some(Path::new("/var/lib/i/planned"))
    );
    assert_eq!(
        d.forwarding_state_after_crash,
        config::CrashForwarding::Replay
    );
    assert_eq!(d.max_originated_routes_v4.unwrap().get(), 1000);
    assert_eq!(d.max_originated_routes_v6.unwrap().get(), 500);
    assert_eq!(d.originated_routes_warn_percent, 80);
    assert_eq!(
        d.tcp_md5_enforcement,
        config::TcpMd5EnforcementConfig::BestEffort
    );
    assert!(matches!(
        d.shutdown_mode,
        crate::shutdown::ShutdownMode::Retain
    ));

    let m = &d.management;
    assert_eq!(m.address.to_string(), "127.0.0.4");
    assert!(m.reflection && m.allow_insecure);
    assert_eq!(m.max_connections.get(), 32);
    let tls = m.tls.as_ref().unwrap();
    assert_eq!(tls.certificate, Path::new("server.pem"));
    assert_eq!((tls.read_clients.len(), tls.write_clients.len()), (1, 2));

    let r = d.rpki.as_ref().unwrap();
    assert_eq!((r.host.as_str(), r.port), ("192.0.2.30", 8282));
    assert!(r.reject_invalid && r.reject_invalid_on_export);
    assert_eq!(r.max_answer_records.get(), 1_000_000);
}

/// Each peer reads back to the values in the file: its own serialisation holds
/// every key the file sets, with the same value.
#[test]
fn every_peer_setting_keeps_its_value() {
    let document: toml::Table = toml::from_str(EVERY_KEY).unwrap();
    let written = document["peers"].as_array().unwrap();
    let cfg = parse(EVERY_KEY);
    assert_eq!(cfg.peers.len(), written.len());
    for (peer, written) in cfg.peers.iter().zip(written) {
        let read = toml::Table::try_from(peer).unwrap();
        for (key, value) in written.as_table().unwrap() {
            assert_eq!(read.get(key), Some(value), "{}: {key}", peer.address);
        }
    }
}

/// The other values of the settings that take one of a fixed set.
#[test]
fn every_configuration_choice_is_still_read() {
    for setting in [
        "tcp_md5_enforcement = \"required\"",
        "tcp_md5_enforcement = \"best-effort\"",
        "shutdown_mode = \"withdraw\"",
        "shutdown_mode = \"retain\"",
        "forwarding_state_after_crash = false",
        "forwarding_state_after_crash = \"replay\"",
    ] {
        parse(&format!(
            "[daemon]\nlocal_as = 64500\nbgp_id = \"192.0.2.10\"\n{setting}\n"
        ));
    }
}

/// The file above holds every key there is, so that a new one is protected
/// from the release that adds it. The keys come from the error for a key that
/// no table has.
#[test]
fn the_committed_configuration_holds_every_key() {
    for (table, committed) in keys(EVERY_KEY) {
        // A table's first line, so that nothing else in it is judged first.
        let text = if table.is_empty() {
            format!("no_such_key = 1\n{EVERY_KEY}")
        } else {
            EVERY_KEY.replacen(
                &format!("\n{table}\n"),
                &format!("\n{table}\nno_such_key = 1\n"),
                1,
            )
        };
        let error = toml::from_str::<Config>(&text)
            .err()
            .unwrap_or_else(|| panic!("{table}: accepted an unknown key"));
        let (key, known) = error
            .message()
            .split_once(", expected ")
            .unwrap_or_else(|| panic!("{table}: {error}"));
        assert!(key.contains("no_such_key"), "{table}: {key}");
        let known: BTreeSet<String> = known
            .split('`')
            .skip(1)
            .step_by(2)
            .map(Into::into)
            .collect();
        assert_eq!(
            committed, known,
            "{table}: add the new key to tests/formats/config-every-key.toml"
        );
    }
}

// ── The management API ────────────────────────────────────────────────────────

/// The API of the last release, one line per thing a client can depend on.
const API: &str = include_str!("../tests/formats/management-api.txt");
const API_PATH: &str = "tests/formats/management-api.txt";

fn compiled() -> FileDescriptorSet {
    FileDescriptorSet::decode(crate::proto::FILE_DESCRIPTOR_SET).unwrap()
}

/// One line for each message, field, enum value and RPC of `set`, and for each
/// feature `GetFeatures` lists. A line holds everything of its subject that
/// peers of another version rely on: a field's number, type, whether it is
/// repeated, whether its absence can be told from its default, and its name
/// (which generated code, JSON and `grpcurl` use).
fn describe(set: &FileDescriptorSet, features: &[&str]) -> BTreeSet<String> {
    let mut lines = BTreeSet::new();
    for file in &set.file {
        let package = file.package();
        for message in &file.message_type {
            describe_message(package, message, &mut lines);
        }
        for e in &file.enum_type {
            describe_enum(package, e, &mut lines);
        }
        for service in &file.service {
            describe_service(package, service, &mut lines);
        }
    }
    lines.extend(features.iter().map(|f| format!("feature {f}")));
    lines
}

fn describe_message(scope: &str, message: &DescriptorProto, lines: &mut BTreeSet<String>) {
    let name = format!("{scope}.{}", message.name());
    lines.insert(format!("message {name}"));
    for field in &message.field {
        lines.insert(describe_field(&name, message, field));
    }
    for nested in &message.nested_type {
        describe_message(&name, nested, lines);
    }
    for e in &message.enum_type {
        describe_enum(&name, e, lines);
    }
}

fn describe_field(name: &str, message: &DescriptorProto, field: &FieldDescriptorProto) -> String {
    let mut line = format!("field {name} {:03} ", field.number());
    if field.label() == Label::Repeated {
        line.push_str("repeated ");
    }
    if field.proto3_optional() {
        line.push_str("optional ");
    } else if let Some(index) = field.oneof_index {
        let oneof = &message.oneof_decl[usize::try_from(index).unwrap()];
        write!(line, "oneof({}) ", oneof.name()).unwrap();
    }
    match field.r#type() {
        Type::Message | Type::Enum => line.push_str(field.type_name()),
        // `TYPE_UINT32` is written `uint32`, as in the .proto file.
        scalar => line.push_str(&scalar.as_str_name()["TYPE_".len()..].to_lowercase()),
    }
    write!(line, " {}", field.name()).unwrap();
    line
}

fn describe_enum(scope: &str, e: &EnumDescriptorProto, lines: &mut BTreeSet<String>) {
    for value in &e.value {
        lines.insert(format!(
            "enum {scope}.{} {:03} {}",
            e.name(),
            value.number(),
            value.name()
        ));
    }
}

fn describe_service(scope: &str, service: &ServiceDescriptorProto, lines: &mut BTreeSet<String>) {
    for method in &service.method {
        let stream = |on| if on { "stream " } else { "" };
        lines.insert(format!(
            "rpc {scope}.{}/{} ({}{}) returns ({}{})",
            service.name(),
            method.name(),
            stream(method.client_streaming()),
            method.input_type(),
            stream(method.server_streaming()),
            method.output_type(),
        ));
    }
}

fn served_features() -> Vec<&'static str> {
    crate::grpc::FEATURES
        .iter()
        .map(crate::proto::Feature::as_str_name)
        .collect()
}

/// The lines of `committed` that `now` no longer has: what a client of the
/// committed version would miss.
fn missing(committed: &str, now: &BTreeSet<String>) -> Vec<String> {
    committed
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !now.contains(*line))
        .map(str::to_owned)
        .collect()
}

/// Nothing the last release's API had is gone, renumbered, retyped or renamed.
/// Additions pass. `UPDATE_API_SNAPSHOT=1` adds them to the file, which is a
/// step of a release (`RELEASING.md`); it never removes a line.
#[test]
fn the_api_still_has_everything_the_last_release_had() {
    let now = describe(&compiled(), &served_features());
    assert!(
        API.contains("\nfield ") && API.contains("\nrpc "),
        "{API_PATH} is empty"
    );
    let gone = missing(API, &now);
    assert!(
        gone.is_empty(),
        "no longer in the management API as {API_PATH} has it:\n{}\nA client of that version \
         would misread this daemon, or this daemon it. See \"Changing the management API\" in \
         crates/ironbgpd/PERSISTENCE.md",
        gone.join("\n")
    );
    if std::env::var_os("UPDATE_API_SNAPSHOT").is_some() {
        let mut text: String = API
            .lines()
            .filter(|line| line.starts_with('#'))
            .fold(String::new(), |text, line| text + line + "\n");
        for line in &now {
            text.push_str(line);
            text.push('\n');
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(API_PATH);
        std::fs::write(path, text).unwrap();
    }
}

/// The controls for the test above: each change that breaks a client is seen,
/// each addition is not.
#[test]
fn the_api_check_sees_every_breaking_change_and_no_addition() {
    type Change = fn(&mut FileDescriptorSet);
    fn message<'a>(set: &'a mut FileDescriptorSet, name: &str) -> &'a mut DescriptorProto {
        set.file
            .iter_mut()
            .flat_map(|f| &mut f.message_type)
            .find(|m| m.name() == name)
            .unwrap()
    }
    fn add_peer(set: &mut FileDescriptorSet, field: &str) -> usize {
        message(set, "AddPeerRequest")
            .field
            .iter()
            .position(|f| f.name() == field)
            .unwrap()
    }
    fn edit(set: &mut FileDescriptorSet, field: &str, change: fn(&mut FieldDescriptorProto)) {
        let at = add_peer(set, field);
        change(&mut message(set, "AddPeerRequest").field[at]);
    }

    let features = served_features();
    let committed = describe(&compiled(), &features)
        .into_iter()
        .collect::<Vec<_>>()
        .join("\n");
    let breaking: &[(&str, Change)] = &[
        ("a field removed", |s| {
            let at = add_peer(s, "port");
            message(s, "AddPeerRequest").field.remove(at);
        }),
        ("a field renumbered", |s| {
            edit(s, "port", |f| f.number = Some(200));
        }),
        ("a field retyped", |s| {
            edit(s, "port", |f| f.set_type(Type::Sint32));
        }),
        ("a field renamed", |s| {
            edit(s, "port", |f| f.name = Some("tcp_port".into()));
        }),
        ("a field made repeated", |s| {
            edit(s, "port", |f| f.set_label(Label::Repeated));
        }),
        ("a field's presence dropped", |s| {
            edit(s, "advertisement_interval", |f| f.proto3_optional = None);
        }),
        ("two fields' numbers swapped", |s| {
            let (a, b) = (add_peer(s, "port"), add_peer(s, "remote_as"));
            let fields = &mut message(s, "AddPeerRequest").field;
            let number = fields[a].number;
            fields[a].number = fields[b].number;
            fields[b].number = number;
        }),
        ("a message removed", |s| {
            s.file[0].message_type.remove(0);
        }),
        ("an enum value removed", |s| {
            s.file[0].enum_type[0].value.pop();
        }),
        ("an enum value renumbered", |s| {
            s.file[0].enum_type[0].value[1].number = Some(99);
        }),
        ("an RPC removed", |s| {
            s.file[0].service[0].method.remove(0);
        }),
        ("an RPC's answer made a stream", |s| {
            let method = &mut s.file[0].service[0].method[0];
            method.server_streaming = Some(!method.server_streaming());
        }),
    ];
    for (what, change) in breaking {
        let mut set = compiled();
        change(&mut set);
        assert!(
            !missing(&committed, &describe(&set, &features)).is_empty(),
            "not seen: {what}"
        );
    }
    assert_eq!(
        missing(&committed, &describe(&compiled(), &features[1..])),
        [format!("feature {}", features[0])],
        "a feature no longer listed by GetFeatures"
    );

    let mut set = compiled();
    let mut field = message(&mut set, "AddPeerRequest").field[0].clone();
    field.name = Some("later".into());
    field.number = Some(100);
    message(&mut set, "AddPeerRequest").field.push(field);
    let mut added = set.file[0].message_type[0].clone();
    added.name = Some("Later".into());
    set.file[0].message_type.push(added);
    let mut value = set.file[0].enum_type[0].value[0].clone();
    value.name = Some("SESSION_STATE_LATER".into());
    value.number = Some(100);
    set.file[0].enum_type[0].value.push(value);
    let mut method = set.file[0].service[0].method[0].clone();
    method.name = Some("Later".into());
    set.file[0].service[0].method.push(method);
    let more = [&features[..], &["FEATURE_LATER"]].concat();
    let now = describe(&set, &more);
    assert!(now.len() > committed.lines().count() + 4);
    assert_eq!(missing(&committed, &now), [""; 0], "additions");
}
