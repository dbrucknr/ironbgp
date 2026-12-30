//! `AddPeer` can say what a `[[peers]]` entry can, and is held to the same
//! rules (issue #170, ADR-117).
//!
//! The oracle for what a setting means is the config file: a request must give
//! the peer that the file's entry with that setting gives. Which values are
//! refused comes from the RFCs, quoted where they are used.
//!
//! What a peer added this way then does is in `daemon::addpeer_settings_tests`
//! and, on the wire, in `tests/addpeer_settings.rs`.
//!
//! Negative controls, each run and failing as stated:
//! - `peer_from_request` giving `hold_time: None`, the code before:
//!   `each_setting_means_what_the_config_files_key_does` fails naming it.
//! - `stale_route_time` read with 0 as unset: the same test fails on
//!   `stale_route_time = 0`.
//! - The wire numbers of `BgpRole` read as RFC 9234's: it fails on `role`.
//! - `warnings` left empty: `the_caller_is_told_what_check_would_warn_about`.

use std::collections::BTreeSet;

use tonic::{Code, Request};

use super::peer_from_request;
use crate::{
    config::{Config, PeerConfig},
    daemon::{DaemonCommand, accepting_processor},
    proto::{
        AddPeerRequest, BgpRole, OriginatedNextHopMode, PolicyAction,
        peer_service_server::PeerService as _,
    },
    validation::PeerContext,
};

const ADDRESS: &str = "192.0.2.2";
const REMOTE_AS: u32 = 64496;

/// The peer of a `[[peers]]` entry with `line` and nothing else.
fn from_file(line: &str) -> PeerConfig {
    toml::from_str(&format!(
        "address = \"{ADDRESS}\"\nremote_as = {REMOTE_AS}\n{line}\n"
    ))
    .unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// Everything a peer is configured with, by its key in the file.
fn settings(peer: &PeerConfig) -> toml::Table {
    toml::Table::try_from(peer).unwrap()
}

fn plain() -> AddPeerRequest {
    AddPeerRequest {
        address: ADDRESS.into(),
        remote_as: REMOTE_AS,
        ..Default::default()
    }
}

fn with(set: impl FnOnce(&mut AddPeerRequest)) -> AddPeerRequest {
    let mut request = plain();
    set(&mut request);
    request
}

/// Each setting on its own, as the file writes it and as the request does.
/// Where 0, empty or false could be mistaken for unset, that value is here too.
fn each_setting() -> Vec<(&'static str, AddPeerRequest)> {
    vec![
        ("port = 1179", with(|r| r.port = 1179)),
        (
            "import_default = \"accept\"",
            with(|r| r.set_import_default(PolicyAction::Accept)),
        ),
        (
            "import_default_v6 = \"accept\"",
            with(|r| r.set_import_default_v6(PolicyAction::Accept)),
        ),
        (
            "import_default_v6 = \"reject\"",
            with(|r| r.set_import_default_v6(PolicyAction::Reject)),
        ),
        (
            "export_default = \"accept\"",
            with(|r| r.set_export_default(PolicyAction::Accept)),
        ),
        (
            "md5_password = \"key\"",
            with(|r| r.md5_password = "key".into()),
        ),
        ("ebgp_multihop = 2", with(|r| r.ebgp_multihop = Some(2))),
        (
            "ttl_security_hops = 1",
            with(|r| r.ttl_security_hops = Some(1)),
        ),
        ("next_hop_self = true", with(|r| r.next_hop_self = true)),
        (
            "originated_next_hop_v4 = \"preserve\"",
            with(|r| r.set_originated_next_hop_v4(OriginatedNextHopMode::Preserve)),
        ),
        (
            "originated_next_hop_v6 = \"preserve\"",
            with(|r| r.set_originated_next_hop_v6(OriginatedNextHopMode::Preserve)),
        ),
        ("hold_time = 0", with(|r| r.hold_time = Some(0))),
        ("hold_time = 30", with(|r| r.hold_time = Some(30))),
        ("hold_time = 65535", with(|r| r.hold_time = Some(65535))),
        (
            "shutdown_message = \"maintenance\"",
            with(|r| r.shutdown_message = Some("maintenance".into())),
        ),
        (
            "shutdown_message = \"\"",
            with(|r| r.shutdown_message = Some(String::new())),
        ),
        (
            "connect_retry_time = 5",
            with(|r| r.connect_retry_time = Some(5)),
        ),
        (
            "advertisement_interval = 0",
            with(|r| r.advertisement_interval = Some(0)),
        ),
        ("idle_hold_time = 4", with(|r| r.idle_hold_time = Some(4))),
        (
            "max_idle_hold_time = 90",
            with(|r| r.max_idle_hold_time = Some(90)),
        ),
        (
            "automatic_retry_limit = 0",
            with(|r| r.automatic_retry_limit = Some(0)),
        ),
        (
            "automatic_retry_limit = 3",
            with(|r| r.automatic_retry_limit = Some(3)),
        ),
        (
            "send_rate_limit = 70000",
            with(|r| r.send_rate_limit = Some(70_000)),
        ),
        ("max_prefixes_v4 = 0", with(|r| r.max_prefixes_v4 = Some(0))),
        ("max_prefixes_v6 = 9", with(|r| r.max_prefixes_v6 = Some(9))),
        (
            "max_prefixes_restart = 30",
            with(|r| r.max_prefixes_restart = Some(30)),
        ),
        (
            "role = \"provider\"",
            with(|r| r.set_role(BgpRole::Provider)),
        ),
        ("role = \"rs\"", with(|r| r.set_role(BgpRole::Rs))),
        (
            "role = \"rs_client\"",
            with(|r| r.set_role(BgpRole::RsClient)),
        ),
        (
            "role = \"customer\"",
            with(|r| r.set_role(BgpRole::Customer)),
        ),
        ("role = \"peer\"", with(|r| r.set_role(BgpRole::Peer))),
        (
            "confederation_member = true",
            with(|r| r.confederation_member = true),
        ),
        (
            "stale_route_time = 0",
            with(|r| r.stale_route_time = Some(0)),
        ),
        (
            "stale_route_time = 360",
            with(|r| r.stale_route_time = Some(360)),
        ),
        (
            "blackhole_authorized_prefixes = [\"192.0.2.0/24\", \"2001:db8:100::/40\"]",
            with(|r| {
                r.blackhole_authorized_prefixes =
                    vec!["192.0.2.0/24".into(), "2001:db8:100::/40".into()];
            }),
        ),
    ]
}

#[test]
fn each_setting_means_what_the_config_files_key_does() {
    let default = settings(&from_file(""));
    assert_eq!(settings(&peer_from_request(plain()).unwrap()), default);

    for (line, request) in each_setting() {
        let file = settings(&from_file(line));
        let request = settings(&peer_from_request(request).unwrap());
        assert_eq!(request, file, "{line}");
        assert_ne!(file, default, "{line} is the default, so it shows nothing");
    }
}

/// Every key of a `[[peers]]` entry is in [`each_setting`], bar the two every
/// request has and the one `AddPeer` does not carry. The keys are those the
/// parser itself lists when it is given one it does not know.
#[test]
fn no_setting_of_the_config_file_is_missing() {
    let refused = toml::from_str::<PeerConfig>("no_such_key = 1")
        .err()
        .expect("an unknown key is refused")
        .to_string();
    let (_, listed) = refused.split_once("expected one of ").unwrap();
    let keys: BTreeSet<&str> = listed.split('`').skip(1).step_by(2).collect();
    assert!(keys.contains("remote_as"), "{refused}");

    let mut covered: BTreeSet<&str> = each_setting()
        .iter()
        .map(|(line, _)| line.split_once(" = ").unwrap().0)
        .collect();
    covered.extend(["address", "remote_as", "is_rr_client"]);
    assert_eq!(covered, keys);
}

/// What does not fit in the 16 bits the setting has is refused, not cut to
/// another value: 65536 + 30 would be a hold time of 30.
#[test]
fn a_value_past_16_bits_is_refused_by_name() {
    type Setting = fn(&mut AddPeerRequest) -> &mut Option<u32>;
    let settings: [(&str, Setting); 10] = [
        ("hold_time", |r| &mut r.hold_time),
        ("connect_retry_time", |r| &mut r.connect_retry_time),
        ("stale_route_time", |r| &mut r.stale_route_time),
        ("ebgp_multihop", |r| &mut r.ebgp_multihop),
        ("ttl_security_hops", |r| &mut r.ttl_security_hops),
        ("idle_hold_time", |r| &mut r.idle_hold_time),
        ("max_idle_hold_time", |r| &mut r.max_idle_hold_time),
        ("automatic_retry_limit", |r| &mut r.automatic_retry_limit),
        ("advertisement_interval", |r| &mut r.advertisement_interval),
        ("max_prefixes_restart", |r| &mut r.max_prefixes_restart),
    ];
    for (name, setting) in settings {
        for value in [65_536, 65_536 + 30, u32::MAX] {
            let refused = peer_from_request(with(|r| *setting(r) = Some(value)))
                .err()
                .unwrap_or_else(|| panic!("{name} = {value} was accepted"));
            assert_eq!(refused.code(), Code::InvalidArgument);
            assert!(
                refused.message().starts_with(&format!("{name}: {value} ")),
                "{}",
                refused.message()
            );
        }
    }
}

/// An enum value from a newer client is refused rather than read as unset,
/// which would add the peer without what was asked for.
#[test]
fn an_enum_value_this_build_does_not_know_is_refused() {
    for (name, request) in [
        ("role: ", with(|r| r.role = 99)),
        ("import_default: ", with(|r| r.import_default = 99)),
        ("import_default_v6: ", with(|r| r.import_default_v6 = 99)),
        ("export_default: ", with(|r| r.export_default = 99)),
    ] {
        let refused = peer_from_request(request).err().expect(name);
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert!(refused.message().starts_with(name), "{}", refused.message());
    }
}

/// What came of an `AddPeer` in front of a daemon with `daemon_lines`: the
/// warnings, or the refusal. Nothing may reach the daemon with a refusal.
async fn add(daemon_lines: &str, request: AddPeerRequest) -> Result<Vec<String>, String> {
    let config: Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 64511\nbgp_id = \"192.0.2.1\"\n{daemon_lines}\n"
    ))
    .unwrap();
    let state = crate::grpc::tests::arc_state(64511, &[]);
    state.write().await.peer_context = PeerContext::of(&config.daemon);
    let (commands, mut received) = accepting_processor();
    let service = crate::grpc::peer_service_for_tests(state, commands, Default::default());
    let answer = service.add_peer(Request::new(request)).await;
    let added = matches!(received.try_recv(), Ok(DaemonCommand::AddPeer(..)));
    assert_eq!(answer.is_ok(), added, "{answer:?}");
    match answer {
        Ok(response) => Ok(response.into_inner().warnings),
        Err(status) => {
            assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
            Err(status.message().to_owned())
        }
    }
}

/// Settings the file is refused for are refused here, and the message starts
/// with the setting's name.
///
/// - RFC 4271 §4.2: "The Hold Time MUST be either zero or at least three
///   seconds."
/// - RFC 5082 §3: with GTSM the TTL "MUST be set to 255", so no other TTL can
///   be asked for with it.
/// - RFC 9234 §4: "The BGP Role characterizes the relationship between the
///   eBGP speakers forming a session."
/// - RFC 5065 §4: a member is in the speaker's own confederation, so there has
///   to be one, and in another Member-AS.
/// - RFC 7999 §3.3: the prefix is "covered by an equal or shorter prefix that
///   the neighboring network is authorized to advertise": what is written has
///   to be a prefix.
/// - RFC 9003 §3 (at most 128 octets unless more is known to be supported) and
///   §6 (no control characters).
#[tokio::test]
async fn what_the_config_file_is_refused_for_is_refused_here() {
    const LOCAL_AS: u32 = 64511;
    let cases: Vec<(&str, AddPeerRequest)> = vec![
        ("hold_time", with(|r| r.hold_time = Some(1))),
        ("hold_time", with(|r| r.hold_time = Some(2))),
        (
            "connect_retry_time",
            with(|r| r.connect_retry_time = Some(0)),
        ),
        ("ebgp_multihop", with(|r| r.ebgp_multihop = Some(0))),
        ("ebgp_multihop", with(|r| r.ebgp_multihop = Some(256))),
        (
            "ebgp_multihop",
            with(|r| {
                r.ebgp_multihop = Some(2);
                r.remote_as = LOCAL_AS;
            }),
        ),
        ("ttl_security_hops", with(|r| r.ttl_security_hops = Some(0))),
        (
            "ttl_security_hops",
            with(|r| r.ttl_security_hops = Some(255)),
        ),
        (
            "ttl_security_hops",
            with(|r| {
                r.ttl_security_hops = Some(1);
                r.ebgp_multihop = Some(2);
            }),
        ),
        (
            "role",
            with(|r| {
                r.set_role(BgpRole::Peer);
                r.remote_as = LOCAL_AS;
            }),
        ),
        (
            "confederation_member",
            with(|r| r.confederation_member = true),
        ),
        ("idle_hold_time", with(|r| r.idle_hold_time = Some(0))),
        (
            "max_idle_hold_time",
            with(|r| {
                r.idle_hold_time = Some(9);
                r.max_idle_hold_time = Some(8);
            }),
        ),
        (
            "blackhole_authorized_prefixes",
            with(|r| r.blackhole_authorized_prefixes = vec!["192.0.2.5/24".into()]),
        ),
        (
            "blackhole_authorized_prefixes",
            with(|r| r.blackhole_authorized_prefixes = vec!["192.0.2.0/24".into(), "x".into()]),
        ),
        (
            "shutdown_message",
            with(|r| r.shutdown_message = Some("x".repeat(129))),
        ),
        (
            "shutdown_message",
            with(|r| r.shutdown_message = Some("a\nb".into())),
        ),
    ];
    for (name, request) in cases {
        let refused = add("", request.clone()).await.expect_err(name);
        assert!(refused.starts_with(name), "{request:?}: {refused}");
    }
    // The daemon's own settings count: a wait that outlasts what it advertises.
    let refused = add(
        "graceful_restart_time = 60",
        with(|r| r.idle_hold_time = Some(60)),
    )
    .await
    .unwrap_err();
    assert!(refused.starts_with("idle_hold_time"), "{refused}");
    // And with a confederation, a member is accepted.
    let member = with(|r| r.confederation_member = true);
    assert!(
        add("confederation_id = 64500", member)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The answer says what `ironbgpd check` would warn about, and nothing where
/// it would not. RFC 4724 §4.2: with a Restart Time of 120 s and the default
/// 120 s between dials, one failed dial outlasts it.
#[tokio::test]
async fn the_caller_is_told_what_check_would_warn_about() {
    const GR: &str = "graceful_restart_time = 120";
    let named = |warnings: Vec<String>| -> Vec<String> {
        warnings
            .iter()
            .map(|w| w.split_once(": ").expect("a setting's name").0.to_owned())
            .collect()
    };
    assert!(add("", plain()).await.unwrap().is_empty());
    assert_eq!(
        named(add(GR, plain()).await.unwrap()),
        ["connect_retry_time"]
    );
    let quick = with(|r| r.connect_retry_time = Some(5));
    assert!(add(GR, quick).await.unwrap().is_empty());
    let several = with(|r| {
        r.address = "fe80::1".into();
        r.max_prefixes_v4 = Some(0);
    });
    let warnings = add(GR, several).await.unwrap();
    assert!(warnings[0].contains("cannot be dialled"), "{warnings:?}");
    assert_eq!(
        named(warnings),
        ["address", "connect_retry_time", "max_prefixes_v4"]
    );
}
