use std::net::Ipv4Addr;

use super::*;
use crate::{
    config::{ExportDefault, ImportDefault, PeerRole, StaleRouteTime},
    owner_only_file::{Disk, OsDisk},
    persistence::{Action, PerFamily},
};

fn peer(octet: u8, remote_as: u32) -> PeerConfig {
    PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, octet)),
        port: 179,
        remote_as,
        import_default: None,
        import_default_v6: None,
        export_default: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        send_rate_limit: None,
        automatic_retry_limit: None,
        role: None,
        confederation_member: false,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: None,
    }
}

/// Runs `body` as the test `name` in a child process of its own: the
/// test binary is run again, filtered to that one test, and must pass.
///
/// For the tests that check what `tracing` logs. tracing-core caches
/// each callsite's interest process-wide, and while only one scoped
/// subscriber is alive it registers a callsite against the default of
/// whichever thread reaches it first, without a lock. A test running
/// in parallel with no subscriber (`one_invalid_entry_refuses_the_sidecar`
/// logs through the same callsite) can then cache it as never enabled,
/// and the capturing test sees no output. In the child, nothing else
/// runs.
fn in_own_process(name: &str, body: impl FnOnce()) {
    const CHILD: &str = "IRONBGPD_ISOLATED_TEST";
    let module = module_path!();
    let module = module.split_once("::").map_or(module, |(_, m)| m);
    let test = format!("{module}::{name}");
    if std::env::var(CHILD).is_ok_and(|v| v == test) {
        body();
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--test-threads=1"])
        .env(CHILD, &test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{test} failed in its own process:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "{test} did not run in its own process:\n{stdout}\n{stderr}"
    );
}

/// Captures what `f` logs through `tracing`, as plain text. Call it only
/// inside [`in_own_process`].
fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }
    crate::log_capture::guard_interest();
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    (out, text)
}

const SECRET: &str = "review-valid-secret";

/// PR #124 review: `toml::de::Error`'s `Display` quotes the offending
/// source line, so printing it would print a password that sits next to
/// a syntax error. Diagnostics must not echo the file.
#[test]
fn an_unparseable_sidecar_error_does_not_reveal_passwords() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    std::fs::write(
        &path,
        format!(
            "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nmd5_password = \"{SECRET}\" oops\n"
        ),
    )
    .unwrap();

    let error = DynamicPeerStore::new(path).load().err().unwrap();
    assert!(!error.to_string().is_empty());
    assert!(!format!("{error} {error:?}").contains(SECRET), "{error:?}");
}

/// An entry that is not a valid peer (here an `md5_password` over 80 bytes,
/// which older versions accepted) refuses the whole file: starting without
/// that peer would silently drop something an operator added. The file is left
/// for the operator to fix.
#[tokio::test]
async fn one_invalid_entry_refuses_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let original = format!(
        "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n\n\
         [[peers]]\naddress = \"10.0.0.2\"\nremote_as = 65002\nmd5_password = \"{SECRET}-{}\"\n",
        "x".repeat(80)
    );
    std::fs::write(&path, &original).unwrap();
    let store = DynamicPeerStore::new(path.clone());

    let error = store.load().err().unwrap().to_string();
    assert!(error.contains("10.0.0.2"), "{error}");
    assert!(error.contains("too long"), "{error}");
    assert!(!error.contains(SECRET), "{error}");

    assert!(store.upsert(peer(3, 65003)).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

/// A persisted dynamic peer with AS 0 (RFC 7607) is refused like any other
/// invalid entry.
#[test]
fn an_entry_with_as_zero_refuses_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    std::fs::write(&path, "[[peers]]\naddress = \"10.0.0.2\"\nremote_as = 0\n").unwrap();
    let error = DynamicPeerStore::new(path).load().err().unwrap();
    assert!(error.to_string().contains("AS 0"), "{error}");
}

/// A sidecar that cannot be read in full must be left untouched by writes
/// rather than replaced.
#[tokio::test]
async fn an_unusable_sidecar_is_never_overwritten() {
    for original in [
        "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001 garbage\n",
        "version = 4\npeers = []\n",
        "",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        std::fs::write(&path, original).unwrap();
        let store = DynamicPeerStore::new(path.clone());

        assert!(store.load().is_err(), "{original:?}");
        assert!(store.upsert(peer(3, 65003)).await.is_err(), "{original:?}");
        let removed = store.remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await;
        assert!(removed.is_err(), "{original:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

/// The unversioned format is migrated by the next write, not by loading it.
#[tokio::test]
async fn the_next_write_migrates_an_unversioned_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let old = "[[peers]]\naddress = \"10.0.0.1\"\nport = 179\nremote_as = 65001\n";
    std::fs::write(&path, old).unwrap();
    let store = DynamicPeerStore::new(path.clone());

    assert_eq!(store.load().unwrap().peers.len(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);

    store.upsert(peer(2, 65002)).await.unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("version = 1\n"), "{text}");
    assert_eq!(store.load().unwrap().peers.len(), 2);
}

/// A write cut off before its rename leaves a partial `.tmp`. The sidecar
/// still holds what it held, and the next write succeeds.
#[tokio::test]
async fn an_interrupted_write_keeps_the_previous_peers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let store = DynamicPeerStore::new(path.clone());
    store.upsert(peer(1, 65001)).await.unwrap();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, "version = 1\n\n[[peers]]\naddress = \"10.0.").unwrap();

    let loaded = store.load().unwrap().peers;
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].remote_as, 65001);

    store.upsert(peer(2, 65002)).await.unwrap();
    assert_eq!(store.load().unwrap().peers.len(), 2);
    assert!(!tmp.exists());
}

/// A write that fails is reported to the caller and leaves the file alone.
#[tokio::test]
async fn a_failed_write_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let store = DynamicPeerStore::new(path.clone());
    store.upsert(peer(1, 65001)).await.unwrap();
    // A directory in the way of the `.tmp` file.
    std::fs::create_dir(path.with_extension("tmp")).unwrap();

    let error = store.upsert(peer(2, 65002)).await.unwrap_err();
    assert!(matches!(error, StoreError::Write(_)), "{error}");
    assert_eq!(store.load().unwrap().peers.len(), 1);
}

#[test]
fn the_sidecar_is_beside_the_config_file() {
    for (config, sidecar) in [
        (
            "/etc/ironbgp/config.toml",
            "/etc/ironbgp/dynamic_peers.toml",
        ),
        ("config.toml", "dynamic_peers.toml"),
    ] {
        let store = DynamicPeerStore::beside_config(Path::new(config));
        assert_eq!(store.path(), Path::new(sidecar));
    }
}

#[tokio::test]
async fn load_returns_empty_when_file_absent() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));
    assert!(store.load().unwrap().peers.is_empty());
}

#[tokio::test]
async fn upsert_persists_peer() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

    store.upsert(peer(1, 65001)).await.unwrap();

    let loaded = store.load().unwrap().peers;
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].address, Ipv4Addr::new(10, 0, 0, 1));
    assert_eq!(loaded[0].remote_as, 65001);
}

#[tokio::test]
async fn upsert_is_idempotent_by_address() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

    store.upsert(peer(1, 65001)).await.unwrap();
    store.upsert(peer(1, 65002)).await.unwrap(); // same address, different AS

    let loaded = store.load().unwrap().peers;
    assert_eq!(loaded.len(), 1, "upsert must replace, not append");
    assert_eq!(loaded[0].remote_as, 65002, "latest value must win");
}

#[tokio::test]
async fn remove_deletes_peer() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

    store.upsert(peer(1, 65001)).await.unwrap();
    store.upsert(peer(2, 65002)).await.unwrap();
    store
        .remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
        .await
        .unwrap();

    let loaded = store.load().unwrap().peers;
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].address, Ipv4Addr::new(10, 0, 0, 2));
}

#[tokio::test]
async fn remove_unknown_address_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

    store.upsert(peer(1, 65001)).await.unwrap();
    store
        .remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99)))
        .await
        .unwrap(); // not in sidecar

    assert_eq!(store.load().unwrap().peers.len(), 1);
}

#[tokio::test]
async fn sidecar_round_trips_all_fields() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

    let full_peer = PeerConfig {
        ebgp_multihop: Some(3),
        ttl_security_hops: Some(4),
        address: "10.0.0.1".parse().unwrap(),
        port: 1179,
        remote_as: 65001,
        import_default: Some(ImportDefault::Accept),
        import_default_v6: Some(ImportDefault::Reject),
        export_default: Some(ExportDefault::Accept),
        md5_password: Some("s3cr3t".parse().unwrap()),
        is_rr_client: true,
        next_hop_self: true,
        originated_next_hop_v4: crate::config::OriginatedNextHop::Preserve,
        originated_next_hop_v6: crate::config::OriginatedNextHop::Rewrite,
        hold_time: Some(60),
        shutdown_message: Some(
            crate::shutdown::ShutdownMessage::try_from("planned maintenance".to_owned()).unwrap(),
        ),
        connect_retry_time: Some(5),
        advertisement_interval: Some(7),
        max_prefixes_v4: Some(500_000),
        max_prefixes_v6: Some(100_000),
        max_prefixes_restart: Some(300),
        idle_hold_time: Some(8),
        max_idle_hold_time: Some(90),
        send_rate_limit: None,
        automatic_retry_limit: Some(0),
        role: Some(PeerRole::Provider),
        confederation_member: true,
        stale_route_time: StaleRouteTime::from(0),
        blackhole_authorized_prefixes: Some(
            crate::blackhole::BlackholeScope::new(["192.0.2.0/24", "2001:db8:100::/40"]).unwrap(),
        ),
    };
    store.upsert(full_peer.clone()).await.unwrap();

    let loaded = store.load().unwrap().peers;
    let got = &loaded[0];
    assert_eq!(got.port, 1179);
    assert!(matches!(got.import_default, Some(ImportDefault::Accept)));
    assert!(matches!(got.import_default_v6, Some(ImportDefault::Reject)));
    assert!(matches!(got.export_default, Some(ExportDefault::Accept)));
    assert_eq!(got.md5_password, Some("s3cr3t".parse().unwrap()));
    assert!(got.is_rr_client);
    assert_eq!(
        (got.originated_next_hop_v4, got.originated_next_hop_v6),
        (
            crate::config::OriginatedNextHop::Preserve,
            crate::config::OriginatedNextHop::Rewrite
        ),
        "the originated next-hop settings must round-trip, per family"
    );
    assert!(got.next_hop_self);
    assert_eq!(
        (got.ebgp_multihop, got.ttl_security_hops),
        (Some(3), Some(4))
    );
    assert_eq!(got.connect_retry_time, Some(5));
    assert_eq!(got.advertisement_interval, Some(7));
    assert_eq!(
        (
            got.idle_hold_time,
            got.max_idle_hold_time,
            got.automatic_retry_limit
        ),
        (Some(8), Some(90), Some(0)),
        "0 (no bound) must round-trip, not come back as the default"
    );
    assert_eq!(got.hold_time, Some(60));
    assert_eq!(
        got.shutdown_message
            .as_ref()
            .map(crate::shutdown::ShutdownMessage::as_str),
        Some("planned maintenance")
    );
    assert_eq!(
        got.max_prefixes_v4,
        Some(500_000),
        "max_prefixes_v4 must round-trip"
    );
    assert_eq!(
        got.max_prefixes_v6,
        Some(100_000),
        "max_prefixes_v6 must round-trip"
    );
    assert_eq!(
        got.max_prefixes_restart,
        Some(300),
        "max_prefixes_restart must round-trip"
    );
    assert_eq!(got.role, Some(PeerRole::Provider), "role must round-trip");
    assert_eq!(
        got.stale_route_time,
        StaleRouteTime::from(0),
        "a disabled stale timer must round-trip, not come back enabled"
    );
    assert!(
        got.confederation_member,
        "confederation_member must round-trip"
    );
    assert_eq!(
        got.blackhole_authorized_prefixes, full_peer.blackhole_authorized_prefixes,
        "blackhole_authorized_prefixes must round-trip"
    );
}

#[tokio::test]
async fn write_is_atomic_tmp_file_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let store = DynamicPeerStore::new(path.clone());

    store.upsert(peer(1, 65001)).await.unwrap();

    // After a successful write, no .tmp file should remain.
    let tmp = path.with_extension("tmp");
    assert!(
        !tmp.exists(),
        ".tmp file must be cleaned up after atomic rename"
    );
    assert!(path.exists(), "sidecar file must exist after upsert");
}

// ── File permissions (the sidecar holds md5_password in clear text) ──

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn peer_with_password(octet: u8) -> PeerConfig {
    PeerConfig {
        md5_password: Some(SECRET.parse().unwrap()),
        ..peer(octet, 65000 + u32::from(octet))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn new_sidecar_is_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let store = DynamicPeerStore::new(path.clone());

    store.upsert(peer_with_password(1)).await.unwrap();

    assert_eq!(mode_of(&path), 0o600);
}

/// A `.tmp` left by an interrupted write keeps its mode when it is
/// truncated and reused, and the rename would carry that mode over to the
/// sidecar. Unlike the other tests here, this one does not depend on the
/// umask of whoever runs it.
#[cfg(unix)]
#[tokio::test]
async fn stale_tmp_with_looser_mode_does_not_loosen_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, "left over").unwrap();
    set_mode(&tmp, 0o666);
    let store = DynamicPeerStore::new(path.clone());

    store.upsert(peer_with_password(1)).await.unwrap();

    assert_eq!(mode_of(&path), 0o600);
    assert!(!tmp.exists());
    assert_eq!(store.load().unwrap().peers.len(), 1);
}

/// A symlink at the `.tmp` path must be replaced, not written through.
#[cfg(unix)]
#[tokio::test]
async fn symlink_at_tmp_path_is_not_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::write(&elsewhere, "untouched").unwrap();
    std::os::unix::fs::symlink(&elsewhere, path.with_extension("tmp")).unwrap();
    let store = DynamicPeerStore::new(path.clone());

    store.upsert(peer_with_password(1)).await.unwrap();

    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
    assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(mode_of(&path), 0o600);
}

/// A rewrite replaces the file, so a mode the operator chose is not kept,
/// whether it was looser or stricter than 0600.
#[cfg(unix)]
#[tokio::test]
async fn rewrite_replaces_operator_mode_with_owner_only() {
    for chosen in [0o640, 0o644, 0o400] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let store = DynamicPeerStore::new(path.clone());
        store.upsert(peer_with_password(1)).await.unwrap();

        set_mode(&path, chosen);
        store.upsert(peer_with_password(2)).await.unwrap();
        assert_eq!(mode_of(&path), 0o600, "upsert over mode {chosen:o}");

        set_mode(&path, chosen);
        store
            .remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
            .await
            .unwrap();
        assert_eq!(mode_of(&path), 0o600, "remove over mode {chosen:o}");
    }
}

/// A sidecar written by an older version is typically 0644. Loading it at
/// startup removes group and other access without waiting for the next
/// AddPeer, and never adds any access.
#[cfg(unix)]
#[test]
fn load_removes_group_and_other_access() {
    for (before, after) in [(0o644, 0o600), (0o660, 0o600), (0o444, 0o400)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let text = "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n";
        std::fs::write(&path, text).unwrap();
        set_mode(&path, before);

        let peers = DynamicPeerStore::new(path.clone()).load().unwrap().peers;

        assert_eq!(peers.len(), 1);
        assert_eq!(mode_of(&path), after, "loading a {before:o} sidecar");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

/// An unparseable sidecar can still hold passwords: its access is
/// restricted too, and its content is left alone.
#[cfg(unix)]
#[test]
fn load_restricts_unparseable_sidecar_without_rewriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let text = format!("[[peers]]\nmd5_password = \"{SECRET}\" garbage\n");
    std::fs::write(&path, &text).unwrap();
    set_mode(&path, 0o644);

    assert!(DynamicPeerStore::new(path.clone()).load().is_err());

    assert_eq!(mode_of(&path), 0o600);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

/// Only a regular file is restricted: if the sidecar path leads to
/// something else (a directory here, `/dev/null` in practice), its mode
/// is not the daemon's to change.
#[cfg(unix)]
#[test]
fn load_does_not_change_mode_of_non_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a-directory");
    std::fs::create_dir(&target).unwrap();
    set_mode(&target, 0o755);
    let path = dir.path().join("dynamic_peers.toml");
    std::os::unix::fs::symlink(&target, &path).unwrap();

    assert!(DynamicPeerStore::new(path).load().is_err());

    assert_eq!(mode_of(&target), 0o755);
}

/// The tightening at load is reported, so the operator knows the
/// passwords were exposed.
#[cfg(unix)]
#[test]
fn load_logs_the_mode_change_without_passwords() {
    in_own_process("load_logs_the_mode_change_without_passwords", || {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        std::fs::write(
            &path,
            format!(
                "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nmd5_password = \"{SECRET}\"\n"
            ),
        )
        .unwrap();
        set_mode(&path, 0o644);

        let (_, logs) = capture_logs(|| DynamicPeerStore::new(path.clone()).load().unwrap());
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("0644"), "{logs}");
        assert!(logs.contains("0600"), "{logs}");
        assert!(!logs.contains(SECRET), "password leaked into logs: {logs}");

        let (_, logs) = capture_logs(|| DynamicPeerStore::new(path).load().unwrap());
        assert!(logs.is_empty(), "nothing to report the second time: {logs}");
    });
}

// ── Stored policy changes ───────────────────────────────────────────────

fn stored(octet: u8, direction: Direction) -> StoredPolicy {
    StoredPolicy::new(
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, octet)),
        direction,
        Action::Reject,
        PerFamily::both(Action::Accept),
    )
}

fn saved_policies(store: &DynamicPeerStore) -> Vec<StoredPolicy> {
    store.load().unwrap().policies
}

#[tokio::test]
async fn a_policy_change_is_stored_replaced_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));
    let mut writer = store.writer().await;

    writer
        .store_policy(stored(1, Direction::Export))
        .await
        .unwrap();
    writer
        .store_policy(stored(1, Direction::Import))
        .await
        .unwrap();
    writer
        .store_policy(stored(1, Direction::Export))
        .await
        .unwrap();
    assert_eq!(
        saved_policies(&store),
        [stored(1, Direction::Import), stored(1, Direction::Export)]
    );

    writer
        .clear_policy(stored(1, Direction::Import).address, Direction::Import)
        .await
        .unwrap();
    assert_eq!(saved_policies(&store), [stored(1, Direction::Export)]);
}

/// A removed dynamic peer takes its stored policy with it, in one write; a
/// peer the config file names keeps it.
#[tokio::test]
async fn removing_a_peer_takes_its_policy_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));
    let mut writer = store.writer().await;
    for octet in [1, 2] {
        writer.upsert(peer(octet, 65000)).await.unwrap();
        writer
            .store_policy(stored(octet, Direction::Export))
            .await
            .unwrap();
    }
    let address = |octet| stored(octet, Direction::Export).address;

    writer
        .remove(address(1), Removal::PeerAndPolicies)
        .await
        .unwrap();
    writer.remove(address(2), Removal::PeerOnly).await.unwrap();

    let contents = store.load().unwrap();
    assert!(contents.peers.is_empty());
    assert_eq!(contents.policies, [stored(2, Direction::Export)]);
}

/// Fails the named step, as a full or failing disk would.
struct FailingDisk(&'static str);

impl Disk for FailingDisk {
    fn sync_file(&self, file: &std::fs::File) -> io::Result<()> {
        if self.0 == "sync_file" {
            return Err(io::Error::other(self.0));
        }
        OsDisk.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        OsDisk.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.0 == "sync_dir" {
            return Err(io::Error::other(self.0));
        }
        OsDisk.sync_dir(dir)
    }
}

/// A write reported as failed must not be applied by the next start, also when
/// the failure comes after the rename.
#[tokio::test]
async fn a_failed_write_leaves_what_was_saved() {
    for step in ["sync_file", "sync_dir"] {
        for existing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            if existing {
                DynamicPeerStore::new(path.clone())
                    .upsert(peer(1, 65001))
                    .await
                    .unwrap();
            }
            let before = std::fs::read(&path).ok();
            let failing = DynamicPeerStore::on(OwnerOnlyFile::on(
                path.clone(),
                std::sync::Arc::new(FailingDisk(step)),
            ));

            let result = failing
                .writer()
                .await
                .store_policy(stored(1, Direction::Export))
                .await;

            assert!(matches!(result, Err(StoreError::Write(_))), "{step}");
            assert_eq!(std::fs::read(&path).ok(), before, "{step}, {existing}");
        }
    }
}

/// Clones are one store: two writers cannot hold it at once.
#[tokio::test]
async fn there_is_one_writer_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));
    let other = store.clone();

    let held = store.writer().await;
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), other.writer()).await;
    assert!(waiting.is_err());
    drop(held);
    other.writer().await;
}

/// A write goes on after its caller is gone, so the lock must too: two writes
/// at once share a temporary file.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_write_keeps_the_lock_until_it_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let (disk, held) = crate::persistence::held_disk::gate();
    let store = DynamicPeerStore::on(OwnerOnlyFile::on(
        dir.path().join("dynamic_peers.toml"),
        disk,
    ));
    let mut writer = store.writer().await;
    let mut write = Box::pin(writer.store_policy(stored(1, Direction::Export)));
    tokio::select! {
        _ = &mut write => panic!("the write is held"),
        () = held.reached() => {}
    }
    drop(write);
    drop(writer);

    let waiting = tokio::time::timeout(std::time::Duration::from_millis(100), store.writer()).await;
    assert!(
        waiting.is_err(),
        "a second writer while the first still writes"
    );

    held.release();
    store.writer().await;
    assert_eq!(
        store.load().unwrap().policies,
        [stored(1, Direction::Export)]
    );
}
