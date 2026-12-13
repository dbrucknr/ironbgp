//! The originated-route store (ADR-073): what a start believes, and what each
//! failure leaves for the next one.
//!
//! The rule every test checks is the one F = 1 depends on: a start believes
//! the file ([`Opened::Intact`]) only if it holds every change this speaker
//! applied before the stop. Anything else must give F = 0 at the next start.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
};

use prost::Message as _;

use super::*;

fn v4(prefix: &str) -> Key {
    Key::v4(prefix.parse().unwrap())
}

fn v6(prefix: &str) -> Key {
    Key::v6(prefix.parse().unwrap())
}

fn payload(prefix: &str, med: u32) -> Vec<u8> {
    crate::proto::Route {
        prefix: prefix.to_owned(),
        next_hop: "192.0.2.1".to_owned(),
        med: Some(med),
        ..crate::proto::Route::default()
    }
    .encode_to_vec()
}

/// Failures reported to the daemon, as `(error, invalidated)` text.
#[derive(Clone, Default)]
struct Reported(Arc<StdMutex<Vec<String>>>);

impl Reported {
    fn hook(&self) -> OnFailure {
        let seen = Arc::clone(&self.0);
        Arc::new(move |failed: &Failed| seen.lock().unwrap().push(failed.to_string()))
    }

    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn open(path: &Path) -> (Option<OriginatedStore>, Opened) {
    OriginatedStore::open(path, Reported::default().hook())
}

/// A store as a process keeps it once every configured peer has had a
/// session whose first OPEN cleared F (#501): opened, then confirmed. What a
/// test of anything else starts from, so that the next start may believe it.
async fn open_confirmed(path: &Path) -> (Option<OriginatedStore>, Opened) {
    let (store, opened) = open(path);
    store.as_ref().expect("a store").confirm().await;
    (store, opened)
}

fn intact(opened: &Opened) -> Contents {
    match opened {
        Opened::Intact(contents) => *contents,
        other => panic!("expected an intact store, got {other:?}"),
    }
}

async fn persist(store: &OriginatedStore, f: impl FnOnce(&mut Changes)) {
    let mut changes = Changes::default();
    f(&mut changes);
    store.journal().await.persist(changes).await;
}

/// What the file says each prefix holds, by the test's own reading of the
/// format: the last record of a prefix wins, and a withdrawal removes it.
/// Records before the last mark are reported apart.
fn fold(path: &Path) -> (BTreeMap<String, Vec<u8>>, BTreeMap<String, Vec<u8>>) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..MAGIC.len()], MAGIC);
    let mut at = HEADER_LEN;
    let mut records = Vec::new();
    while at < bytes.len() {
        let kind = bytes[at];
        let family = bytes[at + 1];
        let len = bytes[at + 2];
        let addr = match (kind, family) {
            (3, 0) => 0,
            (_, 4) => 4,
            (_, 6) => 16,
            other => panic!("unexpected record head {other:?}"),
        };
        let p = at + 3 + addr;
        let n = u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()) as usize;
        let payload = bytes[p + 4..p + 4 + n].to_vec();
        let end = p + 4 + n + 4;
        let crc = u32::from_le_bytes(bytes[end - 4..end].try_into().unwrap());
        assert_eq!(crc, crc32fast::hash(&bytes[at..end - 4]), "record at {at}");
        let key = format!("{family}/{:?}/{len}", &bytes[at + 3..at + 3 + addr]);
        records.push((kind, key, payload));
        at = end;
    }
    let last_mark = records.iter().rposition(|(kind, _, _)| *kind == 3);
    let (mut stale, mut current) = (BTreeMap::new(), BTreeMap::new());
    for (i, (kind, key, payload)) in records.into_iter().enumerate() {
        let before_mark = last_mark.is_some_and(|m| i < m);
        match kind {
            1 => {
                stale.remove(&key);
                current.remove(&key);
                if before_mark {
                    stale.insert(key, payload);
                } else {
                    current.insert(key, payload);
                }
            }
            2 => {
                stale.remove(&key);
                current.remove(&key);
            }
            _ => {}
        }
    }
    (stale, current)
}

fn key_name(key: Key) -> String {
    let n = Key::addr_len(key.family).unwrap();
    format!("{}/{:?}/{}", key.family, &key.addr[..n], key.len)
}

#[tokio::test]
async fn a_first_start_finds_nothing_and_starts_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, opened) = open(&path);
    assert!(matches!(opened, Opened::Missing), "{opened:?}");
    assert!(!opened.preserved(), "nothing preserved: F = 0");
    assert!(store.is_some());
    // The header bytes are the on-disk format: name, version 2, and the
    // belief byte, unconfirmed: nothing was believed before this file (#501).
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"IRONBGP-ORIG\x00\x02\x00",
        "a new store is unconfirmed"
    );
}

/// The branch F = 1 rests on: every change written before the stop is read
/// back intact, and the start marks where its own changes begin.
#[tokio::test]
async fn a_start_after_a_crash_reads_back_every_change_and_marks_them_stale() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    persist(&store, |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
        c.originate(v6("2001:db8::/32"), &payload("2001:db8::/32", 2));
    })
    .await;
    persist(&store, |c| c.withdraw(v4("192.0.2.0/24"))).await;
    // A crash: nothing is closed or flushed beyond what `persist` did.
    drop(store);

    let (store, opened) = open(&path);
    assert!(opened.preserved());
    let contents = intact(&opened);
    assert_eq!(
        (
            contents.originations,
            contents.withdrawals,
            contents.marks,
            contents.torn
        ),
        (2, 1, 0, false)
    );
    let (stale, current) = fold(&path);
    assert_eq!(
        stale.keys().cloned().collect::<Vec<_>>(),
        vec![key_name(v6("2001:db8::/32"))]
    );
    assert!(current.is_empty(), "this process has changed nothing yet");
    assert!(
        store.unwrap().len().await.unwrap() > contents.end,
        "the mark"
    );
}

/// A crash in the middle of an append leaves a record cut short. It was never
/// flushed, so its change was never applied: the start cuts it off and
/// believes the rest.
#[tokio::test]
async fn a_record_torn_by_a_crash_is_cut_off_and_the_rest_believed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 7));
    })
    .await;
    let whole = std::fs::metadata(&path).unwrap().len();
    let mut torn = Changes::default();
    torn.originate(v4("203.0.113.0/24"), &payload("203.0.113.0/24", 9));
    for cut in [1, 3, 9, torn.bytes().len() - 1] {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, &torn.bytes()[..cut]).unwrap();
        drop(file);
        let (_, opened) = open(&path);
        let contents = intact(&opened);
        assert!(contents.torn, "cut at {cut}");
        assert_eq!(contents.originations, 1, "cut at {cut}");
        assert_eq!(contents.end, whole, "cut at {cut}");
        // The start appended its mark after cutting; take it off again so
        // that each cut starts from the same file.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(whole).unwrap();
    }
}

/// Negative control for the torn-tail rule: a record that is all there but
/// wrong is damage, not a torn append, and is not believed.
#[tokio::test]
async fn a_damaged_record_is_not_believed_and_is_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
        c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 2));
    })
    .await;
    drop(store);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[20] ^= 0x40;
    std::fs::write(&path, &bytes).unwrap();

    let (store, opened) = open(&path);
    match &opened {
        Opened::Corrupt { damage, aside } => {
            assert!(matches!(damage, Damage::Record { .. }), "{damage}");
            assert_eq!(aside.as_ref().unwrap(), &corrupt_path(&path));
        }
        other => panic!("expected a damaged store, got {other:?}"),
    }
    assert!(!opened.preserved(), "F = 0");
    assert_eq!(std::fs::read(corrupt_path(&path)).unwrap(), bytes, "kept");
    assert!(store.is_some(), "a new store is started");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        header(false),
        "unconfirmed: a peer may hold routes the damaged one held (#501)"
    );
}

#[test]
fn every_kind_of_damage_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut good = header(true).to_vec();
    let mut changes = Changes::default();
    changes.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    good.extend_from_slice(changes.bytes());
    let record = |kind: u8, family: u8, len: u8, addr: &[u8], payload: &[u8]| {
        let mut out = header(true).to_vec();
        let start = out.len();
        out.extend_from_slice(&[kind, family, len]);
        out.extend_from_slice(addr);
        out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        out.extend_from_slice(payload);
        let crc = crc32fast::hash(&out[start..]);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    };
    let route = payload("192.0.2.0/24", 1);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("short header", MAGIC[..5].to_vec()),
        ("magic alone", MAGIC.to_vec()),
        ("version 1", b"IRONBGP-ORIG\x00\x01\x01".to_vec()),
        ("other belief byte", b"IRONBGP-ORIG\x00\x02\x02".to_vec()),
        ("unknown kind", record(9, 4, 24, &[192, 0, 2, 0], &[])),
        ("unknown family", record(1, 5, 24, &[192, 0, 2, 0], &route)),
        ("prefix too long", record(1, 4, 33, &[192, 0, 2, 0], &route)),
        ("host bits", record(1, 4, 24, &[192, 0, 2, 1], &route)),
        ("not a route", record(1, 4, 24, &[192, 0, 2, 0], &[0xff; 7])),
        (
            "withdrawal payload",
            record(2, 4, 24, &[192, 0, 2, 0], &[1]),
        ),
        ("mark with prefix", record(3, 4, 24, &[], &[])),
        ("mark payload", record(3, 0, 0, &[], &[1])),
        ("bad checksum", {
            let mut bad = good.clone();
            let last = bad.len() - 1;
            bad[last] ^= 1;
            bad
        }),
    ];
    for (name, bytes) in cases {
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        let (_, opened) = open(&path);
        assert!(
            matches!(opened, Opened::Corrupt { .. }),
            "{name}: {opened:?}"
        );
    }
    // The control: the same file, undamaged, is believed.
    let path = dir.path().join("good");
    std::fs::write(&path, &good).unwrap();
    assert_eq!(intact(&open(&path).1).originations, 1);
}

/// A file that cannot be read proves nothing, and must not be believed later
/// either, when it can be read again: this start changes routes without it.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_store_gives_f_0_and_is_invalidated() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        eprintln!("skipped: the mode bits do not bind for this user (root?)");
        return;
    }

    let (store, opened) = open(&path);
    match &opened {
        Opened::Unusable { invalidated, .. } => {
            assert!(
                matches!(invalidated, Invalidation::Removed),
                "{invalidated}"
            );
        }
        other => panic!("expected an unusable store, got {other:?}"),
    }
    assert!(!opened.preserved(), "F = 0");
    assert!(store.is_some(), "a new one is started in its place");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        header(false),
        "unconfirmed: a peer may hold routes the unreadable one held (#501)"
    );
}

/// A symlink at the path is never followed: its target is left alone.
#[cfg(unix)]
#[test]
fn a_symlink_is_not_a_store_and_its_target_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("elsewhere");
    let mut good = header(true).to_vec();
    let mut changes = Changes::default();
    changes.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    good.extend_from_slice(changes.bytes());
    std::fs::write(&target, &good).unwrap();
    let path = dir.path().join("store");
    std::os::unix::fs::symlink(&target, &path).unwrap();

    let (_, opened) = open(&path);
    assert!(matches!(opened, Opened::Unusable { .. }), "{opened:?}");
    assert!(!opened.preserved());
    assert_eq!(std::fs::read(&target).unwrap(), good);
}

/// A write that fails (here a full disk: `/dev/full` answers every write with
/// ENOSPC) leaves a file that can prove nothing. It is invalidated, the store
/// is off for the rest of the process, the failure is reported, and the next
/// start finds nothing to believe.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_disk_while_persisting_invalidates_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let reported = Reported::default();
    let (store, _) = OriginatedStore::open(&path, reported.hook());
    let store = store.unwrap();
    store.confirm().await;
    persist(&store, |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    {
        let mut slot = store.writer.lock().await;
        let Slot::Ready(writer) = &mut *slot else {
            panic!("the store is on");
        };
        writer.file = Arc::new(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        );
    }

    persist(&store, |c| {
        c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 2));
    })
    .await;
    let reports = reported.all();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("removed"), "{reports:?}");
    assert!(!store.is_on().await, "off until the next start");
    assert!(!path.exists());
    // Later changes are not written anywhere, and report nothing more.
    persist(&store, |c| c.withdraw(v4("192.0.2.0/24"))).await;
    assert_eq!(reported.all().len(), 1);

    let (_, opened) = open(&path);
    assert!(matches!(opened, Opened::Missing), "{opened:?}");
    assert!(!opened.preserved(), "the next start has F = 0");
}

/// Negative control for the test above: the same steps with a working disk
/// report nothing and leave a store the next start believes.
#[tokio::test]
async fn without_the_full_disk_the_store_is_believed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let reported = Reported::default();
    let (store, _) = OriginatedStore::open(&path, reported.hook());
    let store = store.unwrap();
    store.confirm().await;
    for prefix in ["192.0.2.0/24", "198.51.100.0/24"] {
        persist(&store, |c| c.originate(v4(prefix), &payload(prefix, 1))).await;
    }
    assert!(reported.all().is_empty());
    assert!(store.is_on().await);
    assert_eq!(intact(&open(&path).1).originations, 2);
}

/// When the name cannot be removed (a directory the daemon cannot write), the
/// file is emptied instead, and an empty file is not believed.
#[cfg(unix)]
#[test]
fn a_store_that_cannot_be_removed_is_emptied() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("ro");
    std::fs::create_dir(&sub).unwrap();
    let path = sub.join("store");
    let mut good = header(true).to_vec();
    let mut changes = Changes::default();
    changes.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    good.extend_from_slice(changes.bytes());
    std::fs::write(&path, &good).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::File::create(sub.join("probe")).is_ok() {
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        eprintln!("skipped: the mode bits do not bind for this user (root?)");
        return;
    }

    let invalidated = invalidate(&path);
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(invalidated, Invalidation::Truncated(_)),
        "{invalidated}"
    );
    assert!(invalidated.succeeded());
    let (_, opened) = open(&path);
    assert!(
        matches!(
            opened,
            Opened::Corrupt {
                damage: Damage::Header,
                ..
            }
        ),
        "{opened:?}"
    );
}

/// A start with the setting off removes the store, so that a later start
/// with it on does not believe routes this one never recorded.
#[test]
fn invalidating_removes_the_store_and_any_compaction_left_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    std::fs::write(&path, header(true)).unwrap();
    std::fs::write(compacting_path(&path), header(true)).unwrap();
    assert!(matches!(invalidate(&path), Invalidation::Removed));
    assert!(!path.exists());
    assert!(!compacting_path(&path).exists());
    assert!(matches!(invalidate(&path), Invalidation::Absent));
}

/// A crash in a compaction, before its rename: the store is the old file,
/// whole, and what the compaction had written is removed.
#[tokio::test]
async fn a_crash_during_compaction_leaves_the_old_store_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    for (i, prefix) in ["192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"]
        .iter()
        .enumerate()
    {
        persist(&store, |c| {
            c.originate(v4(prefix), &payload(prefix, u32::try_from(i).unwrap()));
        })
        .await;
    }
    persist(&store, |c| c.withdraw(v4("198.51.100.0/24"))).await;
    let before = std::fs::read(&path).unwrap();
    // The compaction got as far as writing and flushing its file.
    let len = store.len().await.unwrap();
    drop(write_compacted(&path, len, false, &OsDisk).unwrap());
    assert!(compacting_path(&path).exists());
    drop(store);

    let (_, opened) = open(&path);
    let contents = intact(&opened);
    assert_eq!((contents.originations, contents.withdrawals), (3, 1));
    assert!(!compacting_path(&path).exists());
    assert!(std::fs::read(&path).unwrap().starts_with(&before));
}

/// A disk whose rename or directory flush fails, to drive a compaction's
/// failure after it has written its file.
struct Failing {
    rename: bool,
    sync_dir: bool,
}

impl Disk for Failing {
    fn sync_file(&self, file: &std::fs::File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.rename {
            return Err(io::Error::other("rename refused"));
        }
        std::fs::rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.sync_dir {
            return Err(io::Error::other("directory flush refused"));
        }
        OsDisk.sync_dir(dir)
    }
}

async fn compaction_with(
    disk: Failing,
) -> (
    std::path::PathBuf,
    OriginatedStore,
    Reported,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 2));
    })
    .await;
    drop(store);
    let reported = Reported::default();
    let (store, _) = OriginatedStore::open_on(&path, Arc::new(disk), reported.hook());
    (path, store.unwrap(), reported, dir)
}

/// A rename that fails leaves the old file in place and in use.
#[tokio::test]
async fn a_compaction_whose_rename_fails_keeps_the_old_store() {
    let (path, store, reported, _dir) = compaction_with(Failing {
        rename: true,
        sync_dir: false,
    })
    .await;
    let before = std::fs::read(&path).unwrap();
    store.compact(false).await;
    assert!(reported.all().is_empty());
    assert!(store.is_on().await);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!compacting_path(&path).exists());
    persist(&store, |c| c.withdraw(v4("192.0.2.0/24"))).await;
    assert_eq!(intact(&open(&path).1).withdrawals, 1);
}

/// A rename that could not be made durable could be undone by a power loss,
/// taking later changes with it: the store can prove nothing, and is
/// invalidated.
#[tokio::test]
async fn a_compaction_whose_rename_is_not_durable_invalidates_the_store() {
    let (path, store, reported, _dir) = compaction_with(Failing {
        rename: false,
        sync_dir: true,
    })
    .await;
    store.compact(false).await;
    assert_eq!(reported.all().len(), 1, "{:?}", reported.all());
    assert!(!store.is_on().await);
    let (_, opened) = open(&path);
    assert!(!opened.preserved(), "{opened:?}");
}

/// Compaction keeps exactly what each prefix last held, stale and current
/// apart, and `CompleteReplay`'s compaction drops the stale part. The
/// expectation is the test's own fold of the operations, not the store's.
#[tokio::test]
async fn compaction_keeps_the_last_state_of_each_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let prefixes: Vec<String> = (0..40).map(|i| format!("10.{i}.0.0/16")).collect();
    // A small deterministic generator, so that a failure can be replayed.
    let mut seed = 0x2545_f491_u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % n as u64).unwrap()
    };
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut stale_model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for round in 0..3 {
        let (store, _) = open_confirmed(&path).await;
        let store = store.unwrap();
        if round > 0 {
            // The start made everything before it stale.
            stale_model.extend(std::mem::take(&mut model));
        }
        for step in 0..200 {
            let prefix = prefixes[next(prefixes.len())].clone();
            let key = v4(&prefix);
            if next(3) == 0 {
                persist(&store, |c| c.withdraw(key)).await;
                model.remove(&key_name(key));
                stale_model.remove(&key_name(key));
            } else {
                let bytes = payload(&prefix, step);
                persist(&store, |c| c.originate(key, &bytes)).await;
                stale_model.remove(&key_name(key));
                model.insert(key_name(key), bytes);
            }
            if step == 100 {
                store.compact(false).await;
                let (stale, current) = fold(&path);
                assert_eq!(current, model, "round {round}, step {step}");
                assert_eq!(stale, stale_model, "round {round}, step {step}");
            }
        }
        store.compact(false).await;
        let (stale, current) = fold(&path);
        assert_eq!(current, model, "round {round}");
        assert_eq!(stale, stale_model, "round {round}");
        // One record per prefix the fold holds, plus the mark.
        let contents = intact(&open(&path).1);
        assert_eq!(contents.withdrawals, 0, "round {round}");
        assert_eq!(
            contents.originations,
            u64::try_from(model.len() + stale_model.len()).unwrap(),
            "round {round}"
        );
        // That `open` appended a mark; the next round's open appends another.
    }
    // `CompleteReplay` in a fourth process: only what it wrote stays.
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    stale_model.extend(std::mem::take(&mut model));
    stale_model.extend(std::mem::take(&mut model));
    let key = v4(&prefixes[0]);
    let bytes = payload(&prefixes[0], 999);
    persist(&store, |c| c.originate(key, &bytes)).await;
    store.compact(true).await;
    let (stale, current) = fold(&path);
    assert!(stale.is_empty(), "{stale:?}");
    assert_eq!(current, BTreeMap::from([(key_name(key), bytes)]));
    // A second `CompleteReplay` has nothing left to drop.
    let len = store.len().await;
    store.compact(true).await;
    assert_eq!(store.len().await, len);
}

/// Negative control for the stale/current split: without `drop_stale`, the
/// stale records stay.
#[tokio::test]
async fn compaction_without_complete_replay_keeps_the_stale_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    let (store, _) = open_confirmed(&path).await;
    store.as_ref().unwrap().compact(false).await;
    let (stale, current) = fold(&path);
    assert_eq!(stale.len(), 1);
    assert!(current.is_empty());
}

/// Changes written while a compaction runs are not lost: they are copied
/// after it, under the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_during_a_compaction_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    let mut model = BTreeMap::new();
    for i in 0..2_000u32 {
        let prefix = format!("10.{}.{}.0/24", i / 256, i % 256);
        let bytes = payload(&prefix, i);
        persist(&store, |c| c.originate(v4(&prefix), &bytes)).await;
        model.insert(key_name(v4(&prefix)), bytes);
    }
    let compaction = {
        let store = store.clone();
        tokio::spawn(async move { store.compact(false).await })
    };
    for i in 0..200u32 {
        let prefix = format!("172.16.{i}.0/24");
        let bytes = payload(&prefix, i);
        persist(&store, |c| c.originate(v4(&prefix), &bytes)).await;
        model.insert(key_name(v4(&prefix)), bytes);
        if i % 3 == 0 {
            let gone = format!("10.0.{i}.0/24");
            persist(&store, |c| c.withdraw(v4(&gone))).await;
            model.remove(&key_name(v4(&gone)));
        }
    }
    compaction.await.unwrap();
    let (stale, current) = fold(&path);
    assert!(stale.is_empty());
    assert_eq!(current, model);
}

/// A request cancelled while its change is being written (a client that
/// gives up, a dropped connection) must not leave the store unable to record
/// the next change. Its write finishes on its own; the next change waits for
/// it and is recorded after it. Codex review of #481.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_write_finishes_and_the_next_change_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    // Poll a write once and drop it while its blocking part runs. The first
    // poll almost always finds that part still running; try until it does.
    let mut cancelled = 0;
    for i in 0..50u32 {
        let prefix = format!("10.{i}.0.0/16");
        let mut changes = Changes::default();
        changes.originate(v4(&prefix), &payload(&prefix, i));
        let mut journal = store.journal().await;
        let write = journal.persist(changes);
        tokio::pin!(write);
        let finished = tokio::select! {
            biased;
            () = &mut write => true,
            () = std::future::ready(()) => false,
        };
        if !finished {
            cancelled += 1;
        }
    }
    assert!(
        cancelled > 0,
        "no write was cancelled mid-way; the test proved nothing"
    );
    persist(&store, |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 7));
    })
    .await;
    assert!(
        store.is_on().await,
        "a cancelled request turned the store off"
    );
    drop(store);
    // A request cancelled before its write began (while waiting for the one
    // before) wrote nothing and applied nothing; one cancelled after wrote
    // its change and applied nothing, which the store may hold (a superset).
    // The change made after them all must be there.
    let (_, opened) = open(&path);
    assert!(intact(&opened).originations >= 1, "{cancelled} cancelled");
    // That start marked everything before it stale.
    let (held, _) = fold(&path);
    assert!(
        held.contains_key(&key_name(v4("192.0.2.0/24"))),
        "the change after the cancelled ones was not recorded: {:?}",
        held.keys().collect::<Vec<_>>()
    );
}

/// A new store whose header was written and flushed but whose directory
/// could not be flushed is not kept up to date by this process (it runs
/// without one), so the next start must not believe it. Codex review of #481.
#[tokio::test]
async fn a_new_store_that_cannot_be_started_is_not_left_to_be_believed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, opened) = OriginatedStore::open_on(
        &path,
        Arc::new(Failing {
            rename: false,
            sync_dir: true,
        }),
        Reported::default().hook(),
    );
    assert!(matches!(opened, Opened::Missing), "{opened:?}");
    assert!(store.is_none(), "the store could not be started");
    let (_, opened) = open(&path);
    assert!(
        !opened.preserved(),
        "the next start believed it: {opened:?}"
    );
}

/// A disk whose file flush waits, once, until the test lets it go: holds a
/// compaction at the end of writing its copy.
struct Gate {
    armed: std::sync::atomic::AtomicBool,
    entered: std::sync::mpsc::SyncSender<()>,
    release: StdMutex<std::sync::mpsc::Receiver<()>>,
}

impl Disk for Gate {
    fn sync_file(&self, file: &std::fs::File) -> io::Result<()> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        OsDisk.sync_dir(dir)
    }
}

/// `CompleteReplay` while a compaction that keeps the stale part is under
/// way: that compaction must drop the stale part after it, not forget it.
/// Codex review of #481.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_replay_during_a_compaction_still_drops_the_stale_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    let (entered_tx, entered) = std::sync::mpsc::sync_channel(1);
    let (release, release_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate {
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: entered_tx,
        release: StdMutex::new(release_rx),
    });
    let (store, opened) = OriginatedStore::open_on(&path, gate, Reported::default().hook());
    let store = store.unwrap();
    intact(&opened);
    persist(&store, |c| {
        c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 2));
    })
    .await;
    let compaction = tokio::spawn({
        let store = store.clone();
        async move { store.compact(false).await }
    });
    tokio::task::spawn_blocking(move || entered.recv().unwrap())
        .await
        .unwrap();
    // `CompleteReplay` now: the compaction under way keeps the stale part.
    store.compact(true).await;
    release.send(()).unwrap();
    compaction.await.unwrap();
    let (stale, current) = fold(&path);
    assert!(
        stale.is_empty(),
        "the stale part survived CompleteReplay: {stale:?}"
    );
    assert_eq!(
        current.keys().cloned().collect::<Vec<_>>(),
        vec![key_name(v4("198.51.100.0/24"))]
    );
}

/// Issue #501. A start that did not believe what was at the path (here,
/// damage) begins a new store, and a peer may still retain the routes the
/// damaged one held: the new one holds none of them. A later start must not
/// believe it (F = 0) until it is confirmed, whatever it holds, however
/// intact. RFC 4724 §3: F says "whether the forwarding state ... has indeed
/// been preserved during the previous BGP restart"; ADR-073: anything less
/// than every route a peer could have been sent, read back, is not.
#[tokio::test]
async fn a_store_begun_after_damage_is_not_believed_until_it_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[20] ^= 0x40;
    std::fs::write(&path, &bytes).unwrap();

    // The start that finds the damage, then dies with its new store.
    let (store, opened) = open(&path);
    assert!(matches!(opened, Opened::Corrupt { .. }), "{opened:?}");
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 2));
    })
    .await;
    drop(store);

    // The next start reads it whole, and does not believe it.
    let (store, opened) = open(&path);
    let Opened::Unconfirmed(contents) = opened else {
        panic!("expected an unconfirmed store, got {opened:?}");
    };
    assert!(!opened.preserved(), "#501: F = 0");
    assert_eq!(contents.originations, 1, "kept, stale");
    let store = store.unwrap();
    assert_eq!(store.is_confirmed().await, Some(false), "still unconfirmed");
    drop(store);
    // Nor does the one after: a start that did not believe it never
    // confirms it by itself.
    let (store, opened) = open(&path);
    assert!(matches!(opened, Opened::Unconfirmed(_)), "{opened:?}");

    // Confirmed (every peer told F = 0): the next start believes it.
    let store = store.unwrap();
    store.confirm().await;
    assert_eq!(store.is_confirmed().await, Some(true));
    drop(store);
    let (_, opened) = open(&path);
    assert!(opened.preserved(), "confirmed: {opened:?}");
    assert_eq!(intact(&opened).originations, 1);
}

/// A first start's store is no more believed than one begun after damage:
/// a store can be lost, and a peer may then hold routes from before it.
#[tokio::test]
async fn a_first_store_is_not_believed_until_it_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, opened) = open(&path);
    assert!(matches!(opened, Opened::Missing), "{opened:?}");
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    let (_, opened) = open(&path);
    assert!(matches!(opened, Opened::Unconfirmed(_)), "{opened:?}");
    assert!(!opened.preserved());
}

/// A confirmed store stays confirmed through the next start that believes
/// it, and through compaction with and without the stale part; an
/// unconfirmed one stays unconfirmed through compaction.
#[tokio::test]
async fn compaction_keeps_what_the_header_says() {
    for confirmed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let (store, _) = if confirmed {
            open_confirmed(&path).await
        } else {
            open(&path)
        };
        persist(store.as_ref().unwrap(), |c| {
            c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
        })
        .await;
        drop(store);
        let (store, opened) = open(&path);
        assert_eq!(opened.preserved(), confirmed, "{opened:?}");
        let store = store.unwrap();
        for drop_stale in [false, true] {
            persist(&store, |c| {
                c.originate(v4("198.51.100.0/24"), &payload("198.51.100.0/24", 2));
            })
            .await;
            store.compact(drop_stale).await;
            assert_eq!(
                std::fs::read(&path).unwrap()[..HEADER_LEN],
                header(confirmed),
                "confirmed {confirmed}, drop_stale {drop_stale}"
            );
        }
        drop(store);
        let (_, opened) = open(&path);
        assert_eq!(opened.preserved(), confirmed, "{opened:?}");
    }
}

/// A confirmation while a compaction is writing its copy (which it begins
/// unconfirmed) is carried into the file the compaction renames into place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmation_during_a_compaction_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open(&path);
    persist(store.as_ref().unwrap(), |c| {
        c.originate(v4("192.0.2.0/24"), &payload("192.0.2.0/24", 1));
    })
    .await;
    drop(store);
    let (entered_tx, entered) = std::sync::mpsc::sync_channel(1);
    let (release, release_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate {
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: entered_tx,
        release: StdMutex::new(release_rx),
    });
    let (store, opened) = OriginatedStore::open_on(&path, gate, Reported::default().hook());
    assert!(matches!(opened, Opened::Unconfirmed(_)), "{opened:?}");
    let store = store.unwrap();
    let compaction = tokio::spawn({
        let store = store.clone();
        async move { store.compact(false).await }
    });
    tokio::task::spawn_blocking(move || entered.recv().unwrap())
        .await
        .unwrap();
    store.confirm().await;
    release.send(()).unwrap();
    compaction.await.unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap()[..HEADER_LEN],
        header(true),
        "the compacted file lost the confirmation"
    );
    drop(store);
    let (_, opened) = open(&path);
    assert!(opened.preserved(), "{opened:?}");
}

/// What the store costs at the deployment's size: 2.9M IPv4 routes written in
/// batches of 10,000 (as a controller replays), read back by a start, and
/// compacted by `CompleteReplay`. Prints the figures; asserts only that the
/// store is believed. Run with
/// `cargo test --release -p ironbgpd --bin ironbgpd store_at_table_size -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement at table size; minutes in a debug build"]
async fn store_at_table_size() {
    use std::time::Instant;
    const ROUTES: u32 = 2_900_000;
    const BATCH: u32 = 10_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, _) = open_confirmed(&path).await;
    let store = store.unwrap();
    let route = |i: u32| {
        let prefix = format!("{}.{}.{}.0/24", 1 + i / 65_536, (i / 256) % 256, i % 256);
        let payload = crate::proto::Route {
            prefix: prefix.clone(),
            peer_address: "local".to_owned(),
            next_hop: "192.0.2.1".to_owned(),
            communities: vec![0xFFFF_029A],
            ..crate::proto::Route::default()
        }
        .encode_to_vec();
        (v4(&prefix), payload)
    };
    let started = Instant::now();
    let mut slowest = std::time::Duration::ZERO;
    for batch in 0..ROUTES / BATCH {
        let mut changes = Changes::default();
        for i in batch * BATCH..(batch + 1) * BATCH {
            let (key, payload) = route(i);
            changes.originate(key, &payload);
        }
        let one = Instant::now();
        store.journal().await.persist(changes).await;
        slowest = slowest.max(one.elapsed());
    }
    let written = started.elapsed();
    let size = std::fs::metadata(&path).unwrap().len();
    drop(store);

    let read = Instant::now();
    let (store, opened) = open(&path);
    let read = read.elapsed();
    assert_eq!(intact(&opened).originations, u64::from(ROUTES));
    let store = store.unwrap();

    // A replay of the whole table, then `CompleteReplay`.
    for batch in 0..ROUTES / BATCH {
        let mut changes = Changes::default();
        for i in batch * BATCH..(batch + 1) * BATCH {
            let (key, payload) = route(i);
            changes.originate(key, &payload);
        }
        store.journal().await.persist(changes).await;
    }
    let doubled = std::fs::metadata(&path).unwrap().len();
    let compacted = Instant::now();
    store.compact(true).await;
    let compacted = compacted.elapsed();
    let after = std::fs::metadata(&path).unwrap().len();
    println!(
        "{ROUTES} routes in batches of {BATCH}: written in {written:.2?} (slowest batch \
         {slowest:.2?}), {size} bytes; read back in {read:.2?}; after a full replay {doubled} \
         bytes, compacted without the stale part in {compacted:.2?} to {after} bytes"
    );
}
