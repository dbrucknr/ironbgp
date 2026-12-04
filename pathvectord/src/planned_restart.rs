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
//! - **Anything uncertain counts as unplanned**: a record that cannot be
//!   removed is not believed, since a later crash would find it again. Only
//!   the file's existence matters; its text is for people.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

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

/// Removes the record at `path`, and says whether there was one.
///
/// Called once per start, before any session is spawned, whatever the
/// configuration: a record left by an earlier process must not be found again
/// after a later crash.
pub(crate) fn take(path: &Path) -> PreviousStop {
    match std::fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(
                path = %path.display(),
                "the previous process stopped for a planned restart"
            );
            PreviousStop::Planned
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => PreviousStop::Unknown,
        Err(e) => {
            tracing::error!(
                path = %path.display(),
                error = %e,
                "cannot remove the planned-restart record: this start counts as \
                 unplanned, so the Forwarding State bit stays clear"
            );
            PreviousStop::Unknown
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(take(&dir.path().join("x")), PreviousStop::Unknown);
    }

    /// One record, one start: the start that uses it removes it, so a crash
    /// after that start is not taken for a planned restart.
    #[test]
    fn a_record_is_used_by_one_start_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        record(&path).unwrap();
        assert!(path.exists());
        assert_eq!(take(&path), PreviousStop::Planned);
        assert!(!path.exists());
        assert_eq!(take(&path), PreviousStop::Unknown);
    }

    /// A record that cannot be removed would be found again after a crash,
    /// so it is not believed. Here it is a directory, which `remove_file`
    /// refuses.
    #[test]
    fn a_record_that_cannot_be_removed_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pathvectord.toml.planned-restart");
        std::fs::create_dir(&path).unwrap();
        assert_eq!(take(&path), PreviousStop::Unknown);
    }
}
