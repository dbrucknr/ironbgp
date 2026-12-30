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
        send_rate_limit: Some(10_000),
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
        send_rate_limit: None,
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
    let mut known = [
        PEER_KEYS_V1,
        PEER_KEYS_ADDED_V2,
        PEER_KEYS_ADDED_V3,
        PEER_KEYS_ADDED_V4,
    ]
    .concat();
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

/// ADR-123: `send_rate_limit` makes the file version 4, whatever else it holds,
/// and an older version that has it was damaged or edited by hand.
#[test]
fn a_send_rate_limit_makes_the_file_version_4() {
    let line = "send_rate_limit = 10000";
    let limited: PeerConfig = toml::from_str(&format!(
        "address = \"192.0.2.2\"\nremote_as = 65001\n{line}\n"
    ))
    .unwrap();
    let text = encode(&peers_only(vec![version_2_peer(), limited])).unwrap();
    assert!(text.starts_with("version = 4\n"), "{text}");
    let sidecar = decode(&text).unwrap();
    assert_eq!(sidecar.version, FormatVersion::V4);
    assert_eq!(sidecar.contents.peers[1].send_rate_limit, Some(10_000));
    for version in [1, 2, 3] {
        assert!(matches!(
            refused(&format!("version = {version}\n{ENTRY}{line}\n")),
            FormatError::Corrupt(_)
        ));
    }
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
        "version = 5\npeers = []\n".to_owned(),
        // Nothing about the rest of a newer file is assumed.
        "version = 7\n[neighbours]\n".to_owned(),
    ] {
        assert!(
            matches!(refused(&text), FormatError::Newer { found } if found > 4),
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

// ── The committed files (ADR-116) ────────────────────────────────────────────

/// `tests/formats/dynamic_peers-v<version>.toml`: a file an ironbgpd wrote.
fn committed(version: i64) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/formats/dynamic_peers-v{version}.toml"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}. Every version of the sidecar needs a committed file; see \"Changing a \
             format\" in PERSISTENCE.md",
            path.display()
        )
    })
}

/// Every version is still read, whole, and is still what is written for the
/// same contents: a build of that version can read it back.
#[test]
fn the_committed_sidecar_of_every_version_reads_and_writes_the_same() {
    for version in 1..=CURRENT_VERSION {
        let text = committed(version);
        let sidecar = decode(&text).unwrap_or_else(|e| panic!("version {version}: {e}"));
        assert_eq!(sidecar.version.to_string(), format!("version {version}"));
        assert_eq!(encode(&sidecar.contents).unwrap(), text);
    }
}

/// What the committed files mean, written out by hand from `PERSISTENCE.md`
/// and the README's table of keys.
#[test]
fn the_committed_sidecar_means_what_it_did() {
    let Contents { peers, policies } = decode(&committed(1)).unwrap().contents;
    assert_eq!(peers.len(), 2);
    let peer = &peers[0];
    assert_eq!(peer.address.to_string(), "192.0.2.1");
    assert_eq!((peer.port, peer.remote_as), (1179, 65099));
    assert!(matches!(peer.import_default, Some(ImportDefault::Accept)));
    assert!(matches!(
        peer.import_default_v6,
        Some(ImportDefault::Reject)
    ));
    assert!(matches!(peer.export_default, Some(ExportDefault::Accept)));
    assert!(peer.md5_password.is_some() && peer.is_rr_client && peer.next_hop_self);
    assert_eq!(
        (peer.hold_time, peer.connect_retry_time),
        (Some(60), Some(15))
    );
    assert_eq!(
        (
            peer.max_prefixes_v4,
            peer.max_prefixes_v6,
            peer.max_prefixes_restart
        ),
        (Some(10), Some(20), Some(30))
    );
    assert_eq!(peer.role, Some(PeerRole::Provider));
    assert!(peer.confederation_member);
    // 0: stale routes are kept with no limit.
    assert_eq!(peer.stale_route_time.limit(), None);
    assert!(peer.blackhole_authorized_prefixes.is_some());
    assert!(peers[1].import_default.is_none() && peers[1].md5_password.is_none());
    assert_eq!(
        policies,
        [stored(Direction::Import), stored(Direction::Export)]
    );

    let v2 = decode(&committed(2)).unwrap().contents;
    assert_eq!(v2.peers[0].advertisement_interval, Some(0));

    let v3 = decode(&committed(3)).unwrap().contents;
    let peer = &v3.peers[0];
    assert_eq!(
        (peer.ebgp_multihop, peer.ttl_security_hops),
        (Some(2), Some(1))
    );
    assert_eq!(
        (peer.idle_hold_time, peer.max_idle_hold_time),
        (Some(2), Some(120))
    );
    // 0: started again without bound.
    assert_eq!(peer.automatic_retry_limit, Some(0));

    let v4 = decode(&committed(4)).unwrap().contents;
    assert_eq!(v4.peers[0].send_rate_limit, Some(10_000));
}

/// The committed files hold every key of their version, so none can be dropped
/// from the format unseen.
#[test]
fn the_committed_sidecars_hold_every_key() {
    let mut keys: Vec<&str> = PEER_KEYS_V1.to_vec();
    for (version, added) in [
        (1, &[][..]),
        (2, PEER_KEYS_ADDED_V2),
        (3, PEER_KEYS_ADDED_V3),
        (4, PEER_KEYS_ADDED_V4),
    ] {
        keys.extend(added);
        let document: toml::Table = toml::from_str(&committed(version)).unwrap();
        let peer = document["peers"][0].as_table().unwrap();
        for key in &keys {
            assert!(peer.contains_key(*key), "version {version} lacks `{key}`");
        }
        assert_eq!(peer.len(), keys.len(), "version {version}");
    }
}

/// The version after the current one, whatever that is, is refused as newer.
#[test]
fn the_next_version_is_refused_as_newer() {
    let next = CURRENT_VERSION + 1;
    let text = committed(1).replacen("version = 1", &format!("version = {next}"), 1);
    assert_eq!(refused(&text), FormatError::Newer { found: next });
}
