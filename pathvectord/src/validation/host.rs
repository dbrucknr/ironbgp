//! What validation needs to know about the filesystem, behind a port.
//!
//! The rules in [`check_paths`] are pure functions of what a [`Host`] says
//! about each path, so tests supply a fake and need no real directories. The
//! one real adapter is [`OsHost`], which only reads metadata and never creates,
//! writes or removes anything: `pathvectord check` must leave the host as it
//! found it.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{Report, Subject};

/// What is at a path, as far as the daemon's use of it is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathState {
    /// Nothing is there (or an ancestor does not exist).
    Missing,
    /// A regular file, and whether it can be opened for appending.
    File { writable: bool },
    /// A directory, and whether files can be created in it.
    Directory { writable: bool },
    /// Something else: a socket, a device, a dangling link.
    Other,
    /// It cannot be inspected: the reason.
    Unreadable(String),
}

/// The filesystem, as validation sees it.
pub(crate) trait Host {
    fn state(&self, path: &Path) -> PathState;
}

/// The real filesystem.
///
/// Whether a directory is writable is read from its permission bits, which
/// cannot see ACLs, a read-only mount, or what `root` may do. The check can
/// therefore pass where the daemon's own open still fails (the daemon's open
/// is authoritative and reports it), but it does not fail where the daemon
/// would succeed unless every write bit is clear.
pub(crate) struct OsHost;

impl Host for OsHost {
    fn state(&self, path: &Path) -> PathState {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PathState::Missing,
            Err(e) => return PathState::Unreadable(e.to_string()),
        };
        if meta.is_dir() {
            PathState::Directory {
                writable: !meta.permissions().readonly(),
            }
        } else if meta.is_file() {
            // Opening to append neither truncates nor creates.
            PathState::File {
                writable: fs::OpenOptions::new().append(true).open(path).is_ok(),
            }
        } else {
            PathState::Other
        }
    }
}

/// The files the daemon will use that validation can check.
pub(crate) struct Paths<'a> {
    pub(crate) config_file: &'a Path,
    /// The dynamic-peer sidecar.
    pub(crate) sidecar: &'a Path,
    /// The FIB journal, where routes are to be installed (and so recorded).
    pub(crate) fib_journal: Option<&'a Path>,
}

/// The directory a new file at `path` would be created in.
fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
        _ => PathBuf::from("."),
    }
}

fn subject(what: &str, path: &Path) -> Subject {
    Subject::Other(format!("{what} {}", path.display()))
}

pub(crate) fn check_paths(paths: &Paths<'_>, host: &dyn Host, report: &mut Report) {
    if let Some(journal) = paths.fib_journal {
        let at = subject("the FIB journal", journal);
        if journal == paths.config_file || journal == paths.sidecar {
            report.error(
                at.clone(),
                "is also the configuration file or the sidecar; each needs a file of its own",
            );
        }
        match usable_for_writing(journal, host) {
            Ok(()) => {}
            // The daemon asked to install routes does not run without a
            // journal: a route it cannot record it could not remove after a
            // crash.
            Err(why) => report.error(
                at,
                format!(
                    "{why}, and no route is installed that cannot be recorded. Make its \
                     directory writable, set [daemon] fib_journal to a writable path (a \
                     tmpfs is enough), or set [daemon] fib_install = false to run without \
                     installing routes"
                ),
            ),
        }
    }

    let at = subject("the sidecar", paths.sidecar);
    match host.state(paths.sidecar) {
        PathState::Directory { .. } | PathState::Other => {
            report.error(at, "exists but is not a file; remove it or move it aside");
        }
        PathState::Unreadable(why) => {
            report.error(at, format!("cannot be inspected: {why}"));
        }
        // Peers added at run time are saved here, and the daemon runs without
        // it, so this one is a warning.
        _ => {
            if let Err(why) = usable_for_writing(paths.sidecar, host) {
                report.warning(
                    at,
                    format!("{why}; peers and policy changes made over gRPC could not be saved"),
                );
            }
        }
    }
}

/// Whether the daemon could write the file at `path`, creating it if need be.
fn usable_for_writing(path: &Path, host: &dyn Host) -> Result<(), String> {
    match host.state(path) {
        PathState::File { writable: true } => Ok(()),
        PathState::File { writable: false } => Err("is not writable".to_owned()),
        PathState::Directory { .. } | PathState::Other => Err("is not a file".to_owned()),
        PathState::Unreadable(why) => Err(format!("cannot be inspected: {why}")),
        PathState::Missing => {
            let dir = parent_of(path);
            match host.state(&dir) {
                PathState::Directory { writable: true } => Ok(()),
                PathState::Directory { writable: false } => Err(format!(
                    "cannot be created: {} is not writable",
                    dir.display()
                )),
                PathState::Missing => Err(format!(
                    "cannot be created: the directory {} does not exist",
                    dir.display()
                )),
                PathState::File { .. } | PathState::Other => Err(format!(
                    "cannot be created: {} is not a directory",
                    dir.display()
                )),
                PathState::Unreadable(why) => {
                    Err(format!("cannot be created: {} {why}", dir.display()))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A filesystem described by the test.
    #[derive(Default)]
    struct Fake(HashMap<PathBuf, PathState>);

    impl Fake {
        fn with(mut self, path: &str, state: PathState) -> Self {
            self.0.insert(PathBuf::from(path), state);
            self
        }
    }

    impl Host for Fake {
        fn state(&self, path: &Path) -> PathState {
            self.0.get(path).cloned().unwrap_or(PathState::Missing)
        }
    }

    const DIR_OK: PathState = PathState::Directory { writable: true };

    fn run(fake: &Fake, journal: Option<&str>) -> Report {
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: Path::new("/etc/pv/config.toml"),
                sidecar: Path::new("/etc/pv/dynamic_peers.toml"),
                fib_journal: journal.map(Path::new),
            },
            fake,
            &mut report,
        );
        report
    }

    #[test]
    fn a_journal_that_can_be_created_or_appended_is_fine() {
        let fake = Fake::default()
            .with("/var/lib/pv", DIR_OK)
            .with("/etc/pv", DIR_OK);
        assert!(
            run(&fake, Some("/var/lib/pv/journal"))
                .issues()
                .next()
                .is_none()
        );
        let existing = fake.with("/var/lib/pv/journal", PathState::File { writable: true });
        assert!(
            run(&existing, Some("/var/lib/pv/journal"))
                .issues()
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_journal_the_daemon_could_not_write_is_an_error() {
        let base = || Fake::default().with("/etc/pv", DIR_OK);
        let cases = [
            (
                base().with("/var/lib/pv/journal", PathState::File { writable: false }),
                "is not writable",
            ),
            (base().with("/var/lib/pv/journal", DIR_OK), "is not a file"),
            (base(), "the directory /var/lib/pv does not exist"),
            (
                base().with("/var/lib/pv", PathState::Directory { writable: false }),
                "/var/lib/pv is not writable",
            ),
            (
                base().with("/var/lib/pv", PathState::File { writable: true }),
                "/var/lib/pv is not a directory",
            ),
        ];
        for (fake, expected) in cases {
            let report = run(&fake, Some("/var/lib/pv/journal"));
            let errors = report.error_lines();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains(expected), "{errors:?} / {expected}");
        }
    }

    #[test]
    fn no_journal_is_checked_when_routes_are_not_installed() {
        let fake = Fake::default().with("/etc/pv", DIR_OK);
        assert!(run(&fake, None).is_valid());
    }

    #[test]
    fn the_journal_may_not_be_another_file_of_the_daemon() {
        let fake = Fake::default().with("/etc/pv", DIR_OK);
        for shared in ["/etc/pv/config.toml", "/etc/pv/dynamic_peers.toml"] {
            let report = run(&fake, Some(shared));
            assert!(
                report
                    .error_lines()
                    .iter()
                    .any(|e| e.contains("a file of its own")),
                "{shared}"
            );
        }
    }

    #[test]
    fn a_sidecar_that_cannot_be_saved_is_only_a_warning() {
        let fake = Fake::default().with("/etc/pv", PathState::Directory { writable: false });
        let report = run(&fake, None);
        assert!(report.is_valid());
        assert_eq!(report.warning_count(), 1);
        assert!(report.warning_lines()[0].contains("could not be saved"));
    }

    #[test]
    fn a_sidecar_that_is_a_directory_is_an_error() {
        let fake = Fake::default()
            .with("/etc/pv", DIR_OK)
            .with("/etc/pv/dynamic_peers.toml", DIR_OK);
        assert!(!run(&fake, None).is_valid());
    }
}
