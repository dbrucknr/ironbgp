use super::*;
use crate::{
    config::{ExportDefault, ImportDefault, PeerRole, StaleRouteTime},
    persistence::{Action, Direction, PerFamily},
};

fn peers_only(peers: Vec<PeerConfig>) -> Contents {
    Contents {
        peers,
        policies: vec![],
    }
}

fn stored(direction: Direction) -> StoredPolicy {
    StoredPolicy::new(
        "192.0.2.1".parse().unwrap(),
        direction,
        Action::Reject,
        PerFamily::both(Action::Accept),
    )
}

/// A peer with every field set to something that is written out: a field left
/// `None` would not be, and `a_new_peer_field_needs_a_new_format_version` would
/// not see it. (Together they are no peer that validation would accept.) Listing
/// all fields makes adding one a compile error here: see the module docs on what
/// a new field requires.
fn full_peer() -> PeerConfig {
    PeerConfig {
        ebgp_multihop: Some(2),
        ttl_security_hops: Some(1),
        address: "192.0.2.1".parse().unwrap(),
        port: 1179,
        remote_as: 65099,
        import_default: Some(ImportDefault::Accept),
        import_default_v6: Some(ImportDefault::Reject),
        export_default: Some(ExportDefault::Accept),
        md5_password: Some("s3cr3t".parse().unwrap()),
        is_rr_client: true,
        next_hop_self: true,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: Some(60),
        shutdown_message: Some(
            crate::shutdown::ShutdownMessage::try_from("maintenance".to_owned()).unwrap(),
        ),
        connect_retry_time: Some(15),
        advertisement_interval: Some(0),
        max_prefixes_v4: Some(10),
        max_prefixes_v6: Some(20),
        max_prefixes_restart: Some(30),
        idle_hold_time: Some(2),
        max_idle_hold_time: Some(120),
        automatic_retry_limit: Some(0),
        role: Some(PeerRole::Provider),
        confederation_member: true,
        stale_route_time: StaleRouteTime::from(0),
        blackhole_authorized_prefixes: Some(
            crate::blackhole::BlackholeScope::new(["192.0.2.0/24"]).unwrap(),
        ),
    }
}

/// [`full_peer`] without the keys version 3 added.
fn version_2_peer() -> PeerConfig {
    PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        automatic_retry_limit: None,
        ..full_peer()
    }
}

/// The error, for text that must be refused. (`Sidecar` is not `Debug`.)
#[track_caller]
fn refused(text: &str) -> FormatError {
    match decode(text) {
        Ok(_) => panic!("accepted:\n{text}"),
        Err(e) => e,
    }
}

const ENTRY: &str = "[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65001\n";

#[test]
fn a_new_peer_field_needs_a_new_format_version() {
    let table = toml::Table::try_from(full_peer()).unwrap();
    let mut written: Vec<&str> = table.keys().map(String::as_str).collect();
    let mut known = [PEER_KEYS_V1, PEER_KEYS_ADDED_V2, PEER_KEYS_ADDED_V3].concat();
    written.sort_unstable();
    known.sort_unstable();
    assert_eq!(written, known);
}

#[test]
fn what_is_written_is_version_2_and_reads_back() {
    let text = encode(&peers_only(vec![version_2_peer()])).unwrap();
    assert!(text.starts_with("version = 2\n"), "{text}");

    let sidecar = decode(&text).unwrap();
    assert_eq!(sidecar.version, FormatVersion::V2);
    assert_eq!(sidecar.contents.peers[0].advertisement_interval, Some(0));
    assert_eq!(encode(&sidecar.contents).unwrap(), text);
}

/// Without a version 2 key, version 1 is written, so a build that reads only
/// version 1 can still be rolled back to (ADR-056 decision 4, ADR-091).
#[test]
fn what_is_written_without_a_version_2_key_is_version_1() {
    let mut peer = version_2_peer();
    peer.advertisement_interval = None;
    let text = encode(&peers_only(vec![peer])).unwrap();
    assert!(text.starts_with("version = 1\n"), "{text}");

    let sidecar = decode(&text).unwrap();
    assert_eq!(sidecar.version, FormatVersion::V1);
    assert_eq!(encode(&sidecar.contents).unwrap(), text);
}

/// ADR-117: each key version 3 added, on its own beside a plain peer, makes the
/// file version 3, whatever else it holds, and every setting reads back. Before,
/// a file with one was written as version 1, which the same build then refused
/// as corrupt, so the daemon could not start again.
#[test]
fn each_version_3_key_makes_the_file_version_3() {
    let plain = || PeerConfig {
        address: "192.0.2.2".parse().unwrap(),
        advertisement_interval: None,
        ..version_2_peer()
    };
    let lines = [
        "ebgp_multihop = 2",
        "ttl_security_hops = 1",
        "idle_hold_time = 2",
        "max_idle_hold_time = 120",
        "automatic_retry_limit = 0",
    ];
    for line in lines {
        let peer: PeerConfig = toml::from_str(&format!(
            "address = \"192.0.2.1\"\nremote_as = 65001\n{line}\n"
        ))
        .unwrap();
        for peers in [vec![peer.clone(), plain()], vec![plain(), peer.clone()]] {
            let text = encode(&peers_only(peers)).unwrap();
            assert!(text.starts_with("version = 3\n"), "{line}: {text}");
            assert!(text.contains(line), "{line}: {text}");
            let sidecar = decode(&text).unwrap();
            assert_eq!(sidecar.version, FormatVersion::V3);
            assert_eq!(encode(&sidecar.contents).unwrap(), text);
        }
        // In a file of an older version it was damaged or edited by hand.
        for version in [1, 2] {
            let FormatError::Corrupt(why) =
                refused(&format!("version = {version}\n{ENTRY}{line}\n"))
            else {
                panic!("{line} in version {version}: not refused as corrupt");
            };
            assert!(why.contains("unknown key"), "{line}: {why}");
        }
    }
    assert_eq!(lines.len(), PEER_KEYS_ADDED_V3.len(), "a key is not tested");
}

/// A version 1 file never held `advertisement_interval`: one that does was
/// damaged or edited by hand, and is refused rather than read as version 2.
#[test]
fn a_version_2_key_in_a_version_1_file_is_refused() {
    let text = format!("version = 1\n{ENTRY}advertisement_interval = 0\n");
    let FormatError::Corrupt(why) = refused(&text) else {
        panic!("not refused as corrupt");
    };
    assert!(
        why.contains("unknown key `advertisement_interval`"),
        "{why}"
    );
    assert!(decode(&format!("version = 2\n{ENTRY}advertisement_interval = 0\n")).is_ok());
}

#[test]
fn an_empty_list_reads_back() {
    let text = encode(&Contents::default()).unwrap();
    assert!(decode(&text).unwrap().contents.peers.is_empty());
}

/// The text the v0.1.0 release wrote.
#[test]
fn the_unversioned_format_is_read() {
    let sidecar = decode(
        "[[peers]]\naddress = \"10.0.0.5\"\nport = 179\nremote_as = 65099\n\
         is_rr_client = false\nnext_hop_self = false\nmd5_password = \"pw\"\n",
    )
    .unwrap();
    assert_eq!(sidecar.version, FormatVersion::Unversioned);
    assert_eq!(sidecar.contents.peers.len(), 1);
    assert_eq!(sidecar.contents.peers[0].remote_as, 65099);

    assert!(decode("peers = []\n").unwrap().contents.peers.is_empty());
}

/// Releases that predate the version key ignore it, so going back to one does
/// not lose the peers.
#[test]
fn a_reader_that_predates_versions_still_finds_the_peers() {
    #[derive(serde::Deserialize)]
    struct OldSidecarFile {
        #[serde(default)]
        peers: Vec<toml::Table>,
    }
    let text = encode(&peers_only(vec![full_peer()])).unwrap();
    let old: OldSidecarFile = toml::from_str(&text).unwrap();
    assert_eq!(old.peers.len(), 1);
}

#[test]
fn a_newer_version_is_refused_as_newer() {
    for text in [
        "version = 4\npeers = []\n".to_owned(),
        // Nothing about the rest of a newer file is assumed.
        "version = 7\n[neighbours]\n".to_owned(),
    ] {
        assert!(
            matches!(refused(&text), FormatError::Newer { found } if found > 3),
            "{text}"
        );
    }
}

#[test]
fn damaged_text_is_refused() {
    let cases = [
        ("", "no `peers` list"),
        ("\n# emptied\n", "no `peers` list"),
        ("version = 1\n", "no `peers` list"),
        ("version = 0\npeers = []\n", "not a format version"),
        ("version = \"1\"\npeers = []\n", "not a format version"),
        ("peers = 3\n", "no `peers` list"),
        ("peers = [3]\n", "not a table"),
        ("[[peer]]\naddress = \"192.0.2.1\"\n", "no `peers` list"),
        ("peers = []\n[extra]\n", "unknown key `extra`"),
        ("[[peers]]\naddress = \"192.0.2.1\"\n", "remote_as"),
        (
            "[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 0\n",
            "peer entry 1 (192.0.2.1)",
        ),
        (
            "[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65001\nmd5_pasword = \"x\"\n",
            "unknown key `md5_pasword`",
        ),
    ];
    for (text, expected) in cases {
        let error = refused(text);
        assert!(
            matches!(error, FormatError::Corrupt(_)),
            "{text:?}: {error}"
        );
        assert!(error.to_string().contains(expected), "{text:?}: {error}");
    }
}

#[test]
fn one_bad_entry_refuses_the_whole_file() {
    let text = format!("{ENTRY}[[peers]]\naddress = \"192.0.2.2\"\nremote_as = 0\n");
    assert!(refused(&text).to_string().contains("peer entry 2"));
}

#[test]
fn two_entries_for_one_peer_are_refused() {
    let error = refused(&format!("{ENTRY}{ENTRY}"));
    assert!(error.to_string().contains("two entries"), "{error}");
}

#[test]
fn text_that_is_not_toml_is_refused_without_quoting_it() {
    let error = refused("[[peers]]\nmd5_password = \"hunter2\" oops\n");
    assert!(matches!(error, FormatError::Syntax(_)), "{error}");
    assert!(!error.to_string().contains("hunter2"), "{error}");
}

#[test]
fn a_refused_entry_does_not_reveal_its_password() {
    let long = "x".repeat(81);
    for password in [format!("\"{long}\""), "987654321".to_owned()] {
        let error = refused(&format!("{ENTRY}md5_password = {password}\n")).to_string();
        assert!(!error.contains(&long), "{error}");
        assert!(!error.contains("987654321"), "{error}");
    }
}

#[test]
fn stored_policies_read_back() {
    let contents = Contents {
        peers: vec![],
        policies: vec![stored(Direction::Import), stored(Direction::Export)],
    };
    let text = encode(&contents).unwrap();
    assert_eq!(decode(&text).unwrap().contents.policies, contents.policies);
}

#[test]
fn damaged_policy_entries_are_refused() {
    let entry = "[[policy]]\naddress = \"192.0.2.1\"\ndirection = \"import\"\n\
                 action = \"reject\"\nbase_ipv4 = \"accept\"\nbase_ipv6 = \"accept\"\n";
    let versioned = format!("version = 1\npeers = []\n{entry}");
    assert_eq!(decode(&versioned).unwrap().contents.policies.len(), 1);

    for (text, expected) in [
        (format!("peers = []\n{entry}"), "unknown key `policy`"),
        (format!("{versioned}{entry}"), "two stored import policies"),
        (format!("{versioned}extra = 1\n"), "policy entry 1"),
        (
            versioned.replace("action = \"reject\"\n", ""),
            "policy entry 1",
        ),
        (
            versioned.replace("\"reject\"", "\"allow\""),
            "policy entry 1",
        ),
        (
            "version = 1\npeers = []\npolicy = 3\n".to_owned(),
            "not a list",
        ),
    ] {
        let error = refused(&text).to_string();
        assert!(error.contains(expected), "{text:?}: {error}");
    }
}
