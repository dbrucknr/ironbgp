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
//! the stopping one leaves a file saying so: the configuration file's path
//! with `.planned-restart` appended. The rules:
//!
//! - **Written** at the end of a requested `retain` stop, only while the
//!   setting is on (`record`). Nothing else writes it.
//! - **Removed** by every start, the setting on or off, before any session
//!   exists (`take`). So a record is used by at most one start, and a crash
//!   after that start leaves none: the next start finds nothing and clears F.
//! - **A record that cannot be removed stops the start**, before any
//!   session. A process that ran sessions over a record it could not remove
//!   would leave it for the start after its own crash, which would take that
//!   crash for a planned restart. Nothing can mark the record used without
//!   writing to its directory, which is what failed, so no process runs
//!   sessions while one is stuck: the record belongs to the first start that
//!   opens sessions after the planned stop, and to no other.
//! - **A record older than the Restart Time is not believed.** Such a record
//!   was left by a start that could not remove it, then outlived a later
//!   process: a crash of that process must not read as planned. Nor can an
//!   older record matter to the router: RFC 4724 §4.2, "If the session does
//!   not get re-established within the "Restart Time" that the peer
//!   advertised previously, the Receiving Speaker MUST delete all the stale
//!   routes from the peer". Its age is from its modification time; one in the
//!   future is not believed either. Only the file's existence and age matter;
//!   its text is for people.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::owner_only_file::OwnerOnlyFile;

/// How the previous process stopped, as far as this one can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PreviousStop {
    /// The previous process recorded a planned restart, and this process
    /// removed that record before starting any session.
    Planned,
    /// Anything else: a first start, a crash or kill, a `withdraw` stop, a
    /// stop with the setting off, or a record this process could not remove.
    #[default]
    Unknown,
}

/// Where the record for the configuration file at `config` is kept.
pub(crate) fn beside_config(config: &Path) -> PathBuf {
    let mut path = OsString::from(config);
    path.push(".planned-restart");
    path.into()
}

/// Removes the record at `path`, and says whether there was one no older
/// than `restart_time`, the Restart Time this configuration advertises.
///
/// Called once per start, before any session is spawned, whatever the
/// configuration: a record left by an earlier process must not be found again
/// after a later crash.
///
/// # Errors
///
/// Something is at `path` and could not be removed. The start must not go on
/// to open sessions (see the module documentation).
pub(crate) fn take(path: &Path, restart_time: Duration) -> io::Result<PreviousStop> {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|written| written.elapsed());
    match std::fs::remove_file(path) {
        Ok(()) => match age {
            Some(Ok(age)) if age <= restart_time => {
                tracing::info!(
                    path = %path.display(),
                    "the previous process stopped for a planned restart"
                );
                Ok(PreviousStop::Planned)
            }
            age => {
                tracing::warn!(
                    path = %path.display(),
                    ?age,
                    restart_time_secs = restart_time.as_secs(),
                    "a planned-restart record older than the Restart Time, or of unknown \
                     age, is not believed: this start counts as unplanned"
                );
                Ok(PreviousStop::Unknown)
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PreviousStop::Unknown),
        Err(e) => Err(e),
    }
}

/// Records that this process is stopping for a planned restart.
///
/// # Errors
///
/// The write failed. The next start then counts as unplanned, which only
/// costs the restart gap the setting exists to remove.
pub(crate) fn record(path: &Path) -> io::Result<()> {
    let stopped = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    OwnerOnlyFile::new(path.to_owned()).replace(
        format!(
            "# Written by pathvectord at a `retain` stop with \
             forwarding_state_after_restart = true (unix time {stopped}).\n\
             # The next start removes it and sets the Forwarding State bit (ADR-027).\n"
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
            beside_config(Path::new("/etc/pathvectord.toml")),
            PathBuf::from("/etc/pathvectord.toml.planned-restart")
        );
    }

    #[test]
    fn no_record_is_not_a_planned_restart() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            take(&dir.path().join("x"), HOUR).unwrap(),
            PreviousStop::Unknown
        );
    }

    /// One record, one start: the start that uses it removes it, so a crash
    /// after that start is not taken for a planned restart.
    #[test]
    fn a_record_is_used_by_one_start_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        record(&path).unwrap();
        assert!(path.exists());
        assert_eq!(take(&path, HOUR).unwrap(), PreviousStop::Planned);
        assert!(!path.exists());
        assert_eq!(take(&path, HOUR).unwrap(), PreviousStop::Unknown);
    }

    #[test]
    fn the_probe_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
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

    /// Something at the record's path that cannot be removed is an error,
    /// for the start to stop on. Here it is a directory, which `remove_file`
    /// refuses.
    #[test]
    fn a_record_that_cannot_be_removed_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        std::fs::create_dir(&path).unwrap();
        assert!(take(&path, HOUR).is_err());
    }

    /// A start that could not remove a record leaves it behind; if that
    /// process then crashes, the next start must not take the crash for a
    /// planned restart. The Restart Time bounds how old a believed record
    /// can be, since past it the router keeps nothing (RFC 4724 §4.2).
    #[test]
    fn a_record_older_than_the_restart_time_is_not_believed_but_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        record(&path).unwrap();
        let written = std::time::SystemTime::now() - Duration::from_secs(301);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written)
            .unwrap();
        assert_eq!(
            take(&path, Duration::from_secs(300)).unwrap(),
            PreviousStop::Unknown
        );
        assert!(!path.exists());

        record(&path).unwrap();
        assert_eq!(
            take(&path, Duration::from_secs(300)).unwrap(),
            PreviousStop::Planned
        );
    }

    /// A record written "in the future" (the clock went back) has no
    /// trustworthy age.
    #[test]
    fn a_record_from_the_future_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        record(&path).unwrap();
        let written = std::time::SystemTime::now() + Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written)
            .unwrap();
        assert_eq!(take(&path, HOUR).unwrap(), PreviousStop::Unknown);
    }
}
