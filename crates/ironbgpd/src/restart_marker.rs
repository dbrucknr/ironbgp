//! The restart marker: whether a previous BGP instance of this speaker ran,
//! which is what the Restart State (R) bit says (#531, ADR-027's amendment).
//!
//! RFC 4724 §4.1: "To re-establish the session with its peer, the Restarting
//! Speaker MUST set the "Restart State" bit in the Graceful Restart
//! Capability of the OPEN message." A Restarting Speaker is "a router whose
//! BGP has restarted" (§4), after a planned or an unplanned restart alike.
//! §4.2: the bit "MUST NOT be set unless the Receiving Speaker has
//! restarted". So a first start sends R = 0, and every later start R = 1.
//!
//! A process cannot tell a first start from a restart by itself, so the first
//! one leaves a file, at `[daemon] restart_marker`. It has no default, and
//! validation requires it whenever `graceful_restart_time > 0`, the only case
//! in which R can be sent:
//!
//! - **Read once at startup**, before any session can start ([`detect`]).
//!   Absent is a first start. A regular file is a restart, whatever it holds:
//!   one left empty by a crash between creating and writing it still says an
//!   instance ran.
//! - **Created durably when absent**, at the same point: written, the file
//!   flushed, then its directory flushed. Only those two flushes make the
//!   claim hold after a power loss of the host.
//! - **Never removed** by the daemon, at a clean stop or otherwise: a clean
//!   restart is a restart too.
//! - **Created by any start that gets past configuration checks**, so a start
//!   that then fails (a port it cannot bind, say) leaves it, and the next
//!   start sets R. The marker is written before the daemon knows whether it
//!   will get as far as an OPEN, and an earlier instance may have run anyway.
//! - **When it cannot be read, created or flushed**, restart detection is
//!   unavailable: R is 0, which is a fallback, not a claim that this is a
//!   first start. The start goes on, degraded.
//!
//! The operator's `restarting = true` still forces R = 1 (ADR-027's
//! amendment).

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use crate::owner_only_file::{Disk, OsDisk, parent_dir};

/// What a marker this daemon creates holds. Only its existence counts.
const CONTENTS: &str = "# Written by ironbgpd at its first start. Its existence tells every later\n\
                        # start that this speaker has run before, so that its OPENs set the\n\
                        # Restart State bit (RFC 4724 §4.1). Removing it makes the next start\n\
                        # count as a first start.\n";

/// What this start knows about the instances before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Detection {
    /// Not looked for: there is no marker path. Only a harness that does not
    /// go through `preflight` starts this way.
    #[default]
    NotChecked,
    /// No marker, and one is now on disk: no instance ran before this one.
    FirstStart,
    /// A marker: an instance ran before this one.
    Restarted,
    /// The marker could not be read, created or flushed. Nothing is known.
    Unavailable,
}

impl Detection {
    /// Whether this start counts as a restart. Only a marker found says so.
    pub(crate) fn restarted(self) -> bool {
        self == Self::Restarted
    }
}

/// Why restart detection is unavailable.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Whether the marker exists could not be found out.
    Read(io::Error),
    /// Something other than a regular file is at the path. It is left alone.
    NotAFile(&'static str),
    /// There was no marker, and none could be written.
    Create(io::Error),
    /// The marker was written, but the file or its directory could not be
    /// flushed, so it may not survive a power loss. It is left in place.
    Persist(io::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => write!(f, "cannot be read: {e}"),
            Self::NotAFile(kind) => write!(f, "is {kind}, not a regular file; left untouched"),
            Self::Create(e) => write!(f, "cannot be created: {e}"),
            Self::Persist(e) => write!(f, "written, but cannot be flushed to disk: {e}"),
        }
    }
}

/// Reads the marker at `path`, and creates it durably if it is absent.
/// Called once per start, before any session can start.
///
/// # Errors
///
/// Restart detection is unavailable; see [`Failure`].
pub(crate) fn detect(path: &Path) -> Result<Detection, Failure> {
    detect_on(path, &OsDisk)
}

fn detect_on(path: &Path, disk: &dyn Disk) -> Result<Detection, Failure> {
    // Not followed: the path may be in a directory others control.
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => return Ok(Detection::Restarted),
        Ok(meta) => return Err(Failure::NotAFile(kind(&meta.file_type()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::Read(e)),
    }
    // `create_new` fails on anything at the path, a symlink included.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(Failure::Create)?;
    file.write_all(CONTENTS.as_bytes())
        .map_err(Failure::Create)?;
    disk.sync_file(&file).map_err(Failure::Persist)?;
    #[cfg(test)]
    if crate::daemon::mutants::active(crate::daemon::mutants::Mutant::MarkerDirectoryNotFlushed) {
        return Ok(Detection::FirstStart);
    }
    disk.sync_dir(parent_dir(path)).map_err(Failure::Persist)?;
    Ok(Detection::FirstStart)
}

fn kind(file_type: &fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "a symlink"
    } else if file_type.is_dir() {
        "a directory"
    } else {
        "not a regular file"
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::mutants::{self, Mutant};
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Records the flushes, and fails the one named.
    struct Recording {
        steps: Mutex<Vec<&'static str>>,
        fail: Option<&'static str>,
    }

    impl Recording {
        fn failing(fail: Option<&'static str>) -> Self {
            Self {
                steps: Mutex::default(),
                fail,
            }
        }

        fn step(&self, name: &'static str) -> io::Result<()> {
            self.steps.lock().unwrap().push(name);
            if self.fail == Some(name) {
                Err(io::Error::other(format!("{name} failed")))
            } else {
                Ok(())
            }
        }

        fn steps(&self) -> Vec<&'static str> {
            self.steps.lock().unwrap().clone()
        }
    }

    impl Disk for Recording {
        fn sync_file(&self, file: &fs::File) -> io::Result<()> {
            // The contents are written before the file is flushed.
            assert_eq!(file.metadata().unwrap().len(), CONTENTS.len() as u64);
            self.step("sync_file")
        }

        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.step("rename")
        }

        fn sync_dir(&self, _: &Path) -> io::Result<()> {
            self.step("sync_dir")
        }
    }

    fn marker(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("restart-marker")
    }

    /// Contract item 2: absent, the start is a first start, and the marker is
    /// written, the file flushed, then the directory flushed, in that order.
    /// The next start finds it: a restart.
    #[test]
    fn a_first_start_creates_the_marker_durably_and_the_next_start_is_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker(&dir);
        let disk = Recording::failing(None);
        assert!(matches!(detect_on(&path, &disk), Ok(Detection::FirstStart)));
        assert_eq!(disk.steps(), ["sync_file", "sync_dir"]);
        assert!(path.is_file());

        let disk = Recording::failing(None);
        assert!(matches!(detect_on(&path, &disk), Ok(Detection::Restarted)));
        assert_eq!(
            disk.steps(),
            Vec::<&str>::new(),
            "a marker found is not written"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), CONTENTS, "nor changed");
    }

    /// An empty marker (a crash between creating and writing it) still says
    /// an instance ran.
    #[test]
    fn any_regular_file_is_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker(&dir);
        fs::write(&path, "").unwrap();
        assert!(matches!(detect(&path), Ok(Detection::Restarted)));
    }

    /// `tests/formats/restart-marker`, a marker an ironbgpd wrote (ADR-116),
    /// and one of any other version: a restart, and left as it is.
    #[test]
    fn a_marker_of_any_version_is_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker(&dir);
        for text in [
            include_str!("../tests/formats/restart-marker"),
            "version = 9\n",
        ] {
            fs::write(&path, text).unwrap();
            assert!(matches!(detect(&path), Ok(Detection::Restarted)));
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    /// Read failure: a path through a regular file cannot be looked up
    /// (ENOTDIR, whoever runs the test). Nothing is created.
    #[test]
    fn a_marker_that_cannot_be_read_makes_detection_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        fs::write(&file, "").unwrap();
        let path = file.join("marker");
        assert!(matches!(detect(&path), Err(Failure::Read(_))));
    }

    /// A symlink or a directory is not a marker, and is left alone.
    #[test]
    fn something_other_than_a_file_makes_detection_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker(&dir);
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &path).unwrap();
        assert!(matches!(detect(&path), Err(Failure::NotAFile("a symlink"))));
        assert!(!dir.path().join("elsewhere").exists(), "not followed");

        let path = dir.path().join("a-directory");
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            detect(&path),
            Err(Failure::NotAFile("a directory"))
        ));
    }

    /// Creation failure: the directory does not exist.
    #[test]
    fn a_marker_that_cannot_be_created_makes_detection_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("marker");
        assert!(matches!(detect(&path), Err(Failure::Create(_))));
    }

    /// Persist failure, at either flush: unavailable, and the marker is left
    /// in place, so that a later start still has a chance to see it.
    #[test]
    fn a_marker_that_cannot_be_flushed_makes_detection_unavailable() {
        for step in ["sync_file", "sync_dir"] {
            let dir = tempfile::tempdir().unwrap();
            let path = marker(&dir);
            let disk = Recording::failing(Some(step));
            assert!(
                matches!(detect_on(&path, &disk), Err(Failure::Persist(_))),
                "{step}"
            );
            assert!(path.is_file(), "{step}: left in place");
        }
    }

    /// The control for the directory flush: without it, a failed directory
    /// flush goes unreported.
    #[test]
    fn negative_control_marker_directory_not_flushed() {
        let _mutant = mutants::activate(Mutant::MarkerDirectoryNotFlushed);
        let result =
            std::panic::catch_unwind(a_marker_that_cannot_be_flushed_makes_detection_unavailable);
        assert!(result.is_err(), "the mutant must fail the persist test");
        let dir = tempfile::tempdir().unwrap();
        let disk = Recording::failing(None);
        let _ = detect_on(&marker(&dir), &disk);
        assert_eq!(disk.steps(), ["sync_file"]);
    }
}
