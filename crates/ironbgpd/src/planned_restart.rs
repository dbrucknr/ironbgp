//! The record of a planned restart (ADR-027).
//!
//! `forwarding_state_after_restart` sets the Forwarding State (F) bit on the
//! first OPEN after a **planned** restart only. RFC 4724 §4.1: "If one wants to
//! apply graceful restart only when the restart is planned (as opposed to both
//! planned and unplanned restart), then one way to accomplish this would be to
//! set the Forwarding State bit to 1 after a planned restart, and to 0 in all
//! other cases."
//!
//! A starting process cannot tell a planned stop from a crash by itself, so
//! the stopping one leaves a file saying so, at `[daemon]
//! planned_restart_record` (by default the configuration file's path with
//! `.planned-restart` appended).
//!
//! **The intent: a record is evidence of a planned restart for the first
//! start after that stop.** Reuse by a later start is prevented when either
//! the removal or the taint (below) succeeds; when both fail, it is not (see
//! "The limit"). F = 1 needs positive evidence; anything missing, damaged,
//! old or doubtful gives F = 0, the RFC's default.
//! The rules:
//!
//! - **Written** at the end of a requested `retain` stop, only while the
//!   setting is on (`record`), with the line [`PLANNED`]. Nothing else writes
//!   that line.
//! - **Removed** by every start, the setting on or off, before any session
//!   exists (`take`). A record this start removed is believed only if it
//!   holds [`PLANNED`] and nothing else but comments, and is no older than the
//!   Restart Time.
//! - **A record that cannot be removed is not believed, and is tainted** so
//!   that a later start does not believe it: the start that found it is the
//!   first after the stop, and a later one is not. Removing it needs
//!   the directory; tainting does not. The record is rewritten in place
//!   (which needs only write permission on the file) to [`UNTRUSTED`], or
//!   failing that its modification time is set to the epoch (which needs
//!   only ownership), past any Restart Time. The start runs with F = 0 and
//!   reports `planned_restart_record_stuck` as degraded for its lifetime.
//! - **The limit, accepted (ADR-027).** A start that can neither remove the
//!   record nor change the file (a read-only filesystem, or a file the daemon
//!   neither owns nor can write) leaves no trace, and a later start that can
//!   remove it within the Restart Time believes it and sets F = 1 wrongly.
//!   That can blackhole traffic for a while, not only keep old blocks. The
//!   stuck start reports "NOT tainted" in its degraded reason.
//! - **A record older than the Restart Time is not believed.** RFC 4724 §4.2:
//!   "If the session does not get re-established within the "Restart Time"
//!   that the peer advertised previously, the Receiving Speaker MUST delete
//!   all the stale routes from the peer that it is retaining." Its age is
//!   from its modification time; one in the future is not believed either.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::owner_only_file::{Disk, OsDisk, OwnerOnlyFile, parent_dir};

/// The line that makes a record evidence of a planned restart.
pub(crate) const PLANNED: &str = "state = planned";
/// What a start that could not remove a record writes over it.
pub(crate) const UNTRUSTED: &str = "state = untrusted";

/// How the previous process stopped, as far as this one can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PreviousStop {
    /// The previous process recorded a planned restart, and this process
    /// removed that record before starting any session.
    Planned,
    /// Anything else: a first start, a crash or kill, a `withdraw` stop, a
    /// stop with the setting off, or a record this process could not remove
    /// or did not believe.
    #[default]
    Unknown,
}

/// What a start found at the record's path.
#[derive(Debug)]
pub(crate) enum Taken {
    /// Removed durably, and evidence of a planned restart.
    Planned,
    /// Nothing there, or removed durably and not believed.
    Unknown,
    /// There, and could not be removed. Not believed.
    Stuck {
        /// Why it could not be removed.
        error: io::Error,
        /// What was done so that a later start does not believe it.
        taint: Taint,
    },
    /// Something other than a regular file is at the path (a symlink, say).
    /// It is not a record, and it is left exactly as it is: nothing is
    /// followed, removed or written.
    NotAFile {
        /// What is there.
        kind: &'static str,
    },
    /// Removed, but the directory could not be flushed, so after a power
    /// loss the record could come back and be read by a later start. Not
    /// believed.
    NotDurable {
        /// Why the directory could not be flushed.
        error: io::Error,
    },
}

impl Taken {
    pub(crate) fn previous_stop(&self) -> PreviousStop {
        match self {
            Self::Planned => PreviousStop::Planned,
            Self::Unknown
            | Self::Stuck { .. }
            | Self::NotAFile { .. }
            | Self::NotDurable { .. } => PreviousStop::Unknown,
        }
    }
}

/// How a record that could not be removed was made unbelievable.
#[derive(Debug)]
pub(crate) enum Taint {
    /// Rewritten in place to [`UNTRUSTED`].
    Rewritten,
    /// Its modification time set to the epoch, past any Restart Time.
    Backdated,
    /// Neither could be done: the errors of the rewrite and of the backdate.
    Failed(io::Error, io::Error),
}

impl std::fmt::Display for Taint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rewritten => write!(f, "rewritten as untrusted"),
            Self::Backdated => write!(f, "backdated past any Restart Time"),
            Self::Failed(rewrite, backdate) => write!(
                f,
                "NOT tainted (rewrite: {rewrite}; backdate: {backdate}): a later start that \
                 can remove it within the Restart Time would believe it"
            ),
        }
    }
}

/// Where the record for the configuration file at `config` is kept.
pub(crate) fn beside_config(config: &Path) -> PathBuf {
    let mut path = OsString::from(config);
    path.push(".planned-restart");
    path.into()
}

/// Removes the record at `path`, and says whether it is evidence of a planned
/// restart: it holds [`PLANNED`] alone and is no older than `restart_time`, the
/// Restart Time this configuration advertises.
///
/// Called once per start, before any session is spawned, whatever the
/// configuration. A record that cannot be removed is tainted (see the module
/// documentation) and reported as [`Taken::Stuck`].
///
/// Nothing here follows a symlink: the record path may be in a directory
/// others control, and following one could read, truncate or backdate some
/// other file. Something other than a regular file at the path is
/// [`Taken::NotAFile`] and left alone.
pub(crate) fn take(path: &Path, restart_time: Duration) -> Taken {
    take_on(path, restart_time, &OsDisk)
}

fn take_on(path: &Path, restart_time: Duration, disk: &dyn Disk) -> Taken {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Taken::Unknown,
        // Cannot even look: treated as stuck, which is safe, since the taint
        // checks for itself what is there.
        Err(error) => {
            return Taken::Stuck {
                error,
                taint: taint(path),
            };
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Taken::NotAFile {
                kind: kind_of(&meta.file_type()),
            };
        }
        Ok(_) => {}
    }
    // Read before the removal, through the file itself: what is believed is
    // what was removed.
    let read = open_regular(path, false).and_then(|mut file| {
        let written = file.metadata()?.modified()?;
        let mut contents = Vec::new();
        io::Read::read_to_end(&mut file, &mut contents)?;
        Ok((contents, written))
    });
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Taken::Unknown,
        Err(error) => {
            return Taken::Stuck {
                error,
                taint: taint(path),
            };
        }
    }
    // The removal is what keeps a later start from reading the record again,
    // so it must survive a power loss before any session opens.
    if let Err(error) = disk.sync_dir(parent_dir(path)) {
        return Taken::NotDurable { error };
    }
    let (planned, age) = match &read {
        Ok((contents, written)) => (holds_planned(contents), written.elapsed().ok()),
        Err(_) => (false, None),
    };
    match age {
        Some(age) if planned && age <= restart_time => {
            tracing::info!(
                path = %path.display(),
                "the previous process stopped for a planned restart"
            );
            Taken::Planned
        }
        age => {
            tracing::warn!(
                path = %path.display(),
                planned,
                ?age,
                restart_time_secs = restart_time.as_secs(),
                "a planned-restart record that is untrusted, damaged, unreadable, from another \
                 version, older than the Restart Time or of unknown age is not believed: this start counts as \
                 unplanned"
            );
            Taken::Unknown
        }
    }
}

fn kind_of(file_type: &std::fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "a symlink"
    } else if file_type.is_dir() {
        "a directory"
    } else {
        "not a regular file"
    }
}

/// Opens `path` without following a symlink, and only if what was opened is
/// a regular file. Nothing is truncated or created.
fn open_regular(path: &Path, write: bool) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    if write {
        options.write(true);
    } else {
        options.read(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NONBLOCK: a FIFO swapped in after the check must not hang the
        // start; it is refused just below.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::other("is a symlink"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("is not a regular file"));
    }
    Ok(file)
}

/// Whether [`PLANNED`] is all the record says, comments aside. A line this
/// version does not know may limit what the stop claimed (a record of a later
/// version, say), so a record with one is not evidence (ADR-116).
fn holds_planned(contents: &[u8]) -> bool {
    String::from_utf8_lossy(contents)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .eq([PLANNED])
}

/// Makes the record at `path` unbelievable without its directory, through
/// the file itself and only if it is a regular file (see [`open_regular`]):
/// truncated only after that check, and backdated through the same kind of
/// descriptor, so a symlink's target is never touched.
fn taint(path: &Path) -> Taint {
    let rewrite = open_regular(path, true).and_then(|mut file| {
        file.set_len(0)?;
        file.write_all(
            format!(
                "# A start could not remove this record, so it is no longer evidence \
                 of a planned restart (ADR-027).\n{UNTRUSTED}\n"
            )
            .as_bytes(),
        )?;
        file.sync_all()
    });
    let Err(rewrite) = rewrite else {
        return Taint::Rewritten;
    };
    match open_regular(path, false).and_then(|file| file.set_modified(SystemTime::UNIX_EPOCH)) {
        Ok(()) => Taint::Backdated,
        Err(backdate) => Taint::Failed(rewrite, backdate),
    }
}

/// Records that this process is stopping for a planned restart.
///
/// # Errors
///
/// The write failed. The next start then counts as unplanned, which only
/// costs the restart gap the setting exists to remove.
pub(crate) fn record(path: &Path) -> io::Result<()> {
    let stopped = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    OwnerOnlyFile::new(path.to_owned()).replace(
        format!(
            "# Written by ironbgpd at a `retain` stop with \
             forwarding_state_after_restart = true (unix time {stopped}).\n\
             # The next start removes it and sets the Forwarding State bit (ADR-027).\n\
             {PLANNED}\n"
        )
        .as_bytes(),
    )
}

/// Tries now what [`record`] will do at the stop: creates a file at the
/// record's temporary path, beside it, and removes it again.
///
/// The temporary path is used, never the record's own, so a crash between
/// the two steps leaves nothing a later start would believe.
///
/// # Errors
///
/// The directory cannot be written, so the next start will clear the
/// Forwarding State bit whatever the stop.
pub(crate) fn probe(path: &Path) -> io::Result<()> {
    let temporary = crate::owner_only_file::temporary_path(path);
    match std::fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    std::fs::remove_file(&temporary)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn the_record_is_beside_the_config_file() {
        assert_eq!(
            beside_config(Path::new("/etc/ironbgpd.toml")),
            PathBuf::from("/etc/ironbgpd.toml.planned-restart")
        );
    }

    #[test]
    fn no_record_is_not_a_planned_restart() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            take(&dir.path().join("x"), HOUR).previous_stop(),
            PreviousStop::Unknown
        );
    }

    /// One record, one start: the start that uses it removes it, so a crash
    /// after that start is not taken for a planned restart.
    #[test]
    fn a_record_is_used_by_one_start_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        assert!(path.exists());
        assert_eq!(take(&path, HOUR).previous_stop(), PreviousStop::Planned);
        assert!(!path.exists());
        assert_eq!(take(&path, HOUR).previous_stop(), PreviousStop::Unknown);
    }

    #[test]
    fn the_probe_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        probe(&path).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_probe_fails_where_the_record_could_not_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").join("planned-restart");
        assert!(probe(&missing).is_err());
        assert!(record(&missing).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let read_only = dir.path().join("ro");
            std::fs::create_dir(&read_only).unwrap();
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o500)).unwrap();
            let path = read_only.join("planned-restart");
            let probed = probe(&path);
            let recorded = record(&path);
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o700)).unwrap();
            // As root the bits do not bind; then both succeed, which is the
            // agreement this test is about.
            assert_eq!(probed.is_ok(), recorded.is_ok(), "{probed:?} {recorded:?}");
        }
    }

    /// A directory at the record's path is not a record: it is reported and
    /// left alone, neither removed nor backdated.
    #[test]
    fn a_directory_is_not_a_record_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        std::fs::create_dir(&path).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        let taken = take(&path, HOUR);
        assert!(
            matches!(
                taken,
                Taken::NotAFile {
                    kind: "a directory"
                }
            ),
            "{taken:?}"
        );
        assert_eq!(taken.previous_stop(), PreviousStop::Unknown);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
    }

    /// Only a record holding the planned line is evidence.
    #[test]
    fn a_record_without_the_planned_line_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        for text in [
            "",
            "# a comment\n",
            "state = untrusted\n",
            "state = planned-ish\n",
            "state = planned\nstate = untrusted\n",
            // What a later version might write (ADR-116).
            "version = 2\nstate = planned\n",
            "state = planned\nfamilies = ipv4\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(
                take(&path, HOUR).previous_stop(),
                PreviousStop::Unknown,
                "{text:?}"
            );
            assert!(!path.exists());
        }
    }

    /// `tests/formats/planned-restart`, a record an ironbgpd wrote (ADR-116),
    /// is still evidence, and the lines written now, comments aside, are still
    /// its lines, so that the version that wrote it would believe them.
    #[test]
    fn the_committed_record_is_believed_and_still_what_is_written() {
        let committed = include_str!("../tests/formats/planned-restart");
        let says = |text: &str| -> Vec<String> {
            text.lines()
                .filter(|line| !line.starts_with('#'))
                .map(str::to_owned)
                .collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        std::fs::write(&path, committed).unwrap();
        assert_eq!(take(&path, HOUR).previous_stop(), PreviousStop::Planned);

        record(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(says(&written), says(committed));
    }

    /// A disk that records each directory flush, with whether the record
    /// was still there at that moment, and can fail it.
    struct Flushes {
        record: PathBuf,
        fail: bool,
        calls: std::sync::Mutex<Vec<(PathBuf, bool)>>,
    }

    impl Disk for Flushes {
        fn sync_file(&self, file: &std::fs::File) -> io::Result<()> {
            OsDisk.sync_file(file)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsDisk.rename(from, to)
        }

        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((dir.to_owned(), self.record.exists()));
            if self.fail {
                return Err(io::Error::other("injected directory flush failure"));
            }
            OsDisk.sync_dir(dir)
        }
    }

    fn flushes(record: &Path, fail: bool) -> Flushes {
        Flushes {
            record: record.to_owned(),
            fail,
            calls: std::sync::Mutex::default(),
        }
    }

    /// The removal is made durable before the record is believed (Codex on
    /// #394): unlink, then flush the record's directory, then answer. Without
    /// the flush, a power loss after sessions open could bring the record back
    /// for a later start.
    #[test]
    fn the_removal_is_flushed_before_the_record_is_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        let disk = flushes(&path, false);
        let taken = take_on(&path, HOUR, &disk);
        assert!(matches!(taken, Taken::Planned), "{taken:?}");
        assert_eq!(
            *disk.calls.lock().unwrap(),
            [(dir.path().to_owned(), false)],
            "one flush of the record's directory, after the unlink"
        );
    }

    /// A flush that fails gives F = 0, as conservative as a stuck record.
    #[test]
    fn a_removal_that_cannot_be_flushed_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        let taken = take_on(&path, HOUR, &flushes(&path, true));
        assert!(matches!(taken, Taken::NotDurable { .. }), "{taken:?}");
        assert_eq!(taken.previous_stop(), PreviousStop::Unknown);
    }

    #[cfg(unix)]
    fn modified(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    /// A symlink at the record's path is not a record, whatever it points
    /// to, and neither it nor its target is changed (Codex on #394). Here the
    /// target even holds the planned line.
    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_a_record_and_nothing_is_changed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, format!("[daemon]\n{PLANNED}\n")).unwrap();
        let before = (std::fs::read(&target).unwrap(), modified(&target));
        let path = dir.path().join("record");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let disk = flushes(&path, false);
        let taken = take_on(&path, HOUR, &disk);
        assert!(
            matches!(taken, Taken::NotAFile { kind: "a symlink" }),
            "{taken:?}"
        );
        assert_eq!(taken.previous_stop(), PreviousStop::Unknown);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!((std::fs::read(&target).unwrap(), modified(&target)), before);
        assert!(disk.calls.lock().unwrap().is_empty());
    }

    /// Codex's case: the record's path is a symlink to a writable file, in a
    /// directory that blocks removal. The taint, reached here directly as if
    /// the path had been swapped after the check, must not truncate or
    /// backdate the target.
    #[cfg(unix)]
    #[test]
    fn the_taint_never_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, "[daemon]\nlocal_as = 65001\n").unwrap();
        let before = (std::fs::read(&target).unwrap(), modified(&target));
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let path = blocked.join("record");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        set_mode(&blocked, 0o500);
        let taint = taint(&path);
        let taken = take(&path, HOUR);
        set_mode(&blocked, 0o700);
        assert!(matches!(taint, Taint::Failed(..)), "{taint:?}");
        assert!(matches!(taken, Taken::NotAFile { .. }), "{taken:?}");
        assert_eq!(
            (std::fs::read(&target).unwrap(), modified(&target)),
            before,
            "the target is unchanged, byte for byte and in time"
        );
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The case the taint exists for: the directory cannot be written, so
    /// the record stays; the start rewrites it in place, and the start that
    /// can finally remove it does not believe it.
    #[cfg(unix)]
    #[test]
    fn a_stuck_record_is_rewritten_so_no_later_start_believes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        set_mode(dir.path(), 0o500);
        if std::fs::remove_file(&path).is_ok() {
            set_mode(dir.path(), 0o700);
            return; // root: the bits do not bind
        }
        let first = take(&path, HOUR);
        let second = take(&path, HOUR);
        set_mode(dir.path(), 0o700);
        assert!(
            matches!(
                first,
                Taken::Stuck {
                    taint: Taint::Rewritten,
                    ..
                }
            ),
            "{first:?}"
        );
        assert!(matches!(second, Taken::Stuck { .. }), "{second:?}");
        assert!(std::fs::read_to_string(&path).unwrap().contains(UNTRUSTED));
        assert_eq!(take(&path, HOUR).previous_stop(), PreviousStop::Unknown);
        assert!(!path.exists());
    }

    /// A stuck record that cannot be rewritten either (read-only file) is
    /// backdated past any Restart Time instead, which needs only ownership.
    #[cfg(unix)]
    #[test]
    fn a_stuck_read_only_record_is_backdated_instead() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        set_mode(&path, 0o400);
        set_mode(dir.path(), 0o500);
        if std::fs::remove_file(&path).is_ok() {
            set_mode(dir.path(), 0o700);
            return; // root
        }
        let taken = take(&path, HOUR);
        set_mode(dir.path(), 0o700);
        assert!(
            matches!(
                taken,
                Taken::Stuck {
                    taint: Taint::Backdated,
                    ..
                }
            ),
            "{taken:?}"
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains(PLANNED));
        assert_eq!(
            take(&path, Duration::from_secs(4095)).previous_stop(),
            PreviousStop::Unknown
        );
    }

    /// A start that could not remove a record leaves it behind; if that
    /// process then crashes, the next start must not take the crash for a
    /// planned restart. The Restart Time bounds how old a believed record
    /// can be, since past it the router keeps nothing (RFC 4724 §4.2).
    #[test]
    fn a_record_older_than_the_restart_time_is_not_believed_but_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        let written = std::time::SystemTime::now() - Duration::from_secs(301);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written)
            .unwrap();
        assert_eq!(
            take(&path, Duration::from_secs(300)).previous_stop(),
            PreviousStop::Unknown
        );
        assert!(!path.exists());

        record(&path).unwrap();
        assert_eq!(
            take(&path, Duration::from_secs(300)).previous_stop(),
            PreviousStop::Planned
        );
    }

    /// A record written "in the future" (the clock went back) has no
    /// trustworthy age.
    #[test]
    fn a_record_from_the_future_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml.planned-restart");
        record(&path).unwrap();
        let written = std::time::SystemTime::now() + Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written)
            .unwrap();
        assert_eq!(take(&path, HOUR).previous_stop(), PreviousStop::Unknown);
    }
}
