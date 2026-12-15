//! What validation needs to know about the filesystem, behind a port.
//!
//! The rules in [`check_paths`] are pure functions of what a [`Host`] says
//! about each path, so tests supply a fake and need no real directories. The
//! one real adapter is [`OsHost`], which only reads metadata and never creates,
//! writes or removes anything: `ironbgpd check` must leave the host as it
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
    /// A regular file, and whether it can be opened for reading and for
    /// appending.
    File { readable: bool, writable: bool },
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

    /// `path` with its directory resolved, so that two spellings of one file
    /// compare equal: absolute, `..` and symlinked directories followed. The
    /// last component is kept as written, since the daemon removes or
    /// replaces that name and never follows it.
    fn resolve(&self, path: &Path) -> PathBuf {
        path.to_owned()
    }

    /// Whether `path` itself is a symlink (not followed).
    fn is_symlink(&self, _path: &Path) -> bool {
        false
    }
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
            // Neither open truncates, creates or changes anything.
            PathState::File {
                readable: fs::File::open(path).is_ok(),
                writable: fs::OpenOptions::new().append(true).open(path).is_ok(),
            }
        } else {
            PathState::Other
        }
    }

    fn is_symlink(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        match (absolute.parent(), absolute.file_name()) {
            (Some(dir), Some(name)) => fs::canonicalize(dir)
                .map(|dir| dir.join(name))
                .unwrap_or(absolute),
            _ => absolute,
        }
    }
}

/// The files the daemon will use that validation can check.
pub(crate) struct Paths<'a> {
    pub(crate) config_file: &'a Path,
    /// The dynamic-peer sidecar.
    pub(crate) sidecar: Replaced<'a>,
    /// The FIB journal, where routes are to be installed (and so recorded).
    pub(crate) fib_journal: Option<Replaced<'a>>,
    /// The planned-restart record (ADR-027). Every start removes it, whatever
    /// the setting, so it is checked against the other files whatever the
    /// setting.
    pub(crate) planned_restart_record: Option<Replaced<'a>>,
    /// Whether `forwarding_state_after_restart` is on: only then is a record
    /// that cannot be written worth a warning.
    pub(crate) forwarding_state_after_restart: bool,
    /// The restart marker (#531), if configured.
    pub(crate) restart_marker: Option<&'a Path>,
    /// The originated-route store (ADR-073): every start reads it, or
    /// removes it with the setting off, whatever the setting.
    pub(crate) originated_store: Option<&'a Path>,
}

/// A file the daemon reads and then replaces: it writes the new contents to
/// `temporary`, beside it, and renames that over it. Whether the file itself
/// can be written therefore does not matter; its directory, and anything left
/// at `temporary`, do.
pub(crate) struct Replaced<'a> {
    pub(crate) path: &'a Path,
    pub(crate) temporary: PathBuf,
    /// What is done with a file an interrupted write left at `temporary`.
    pub(crate) leftover: Leftover,
}

/// What is done with a file already at a [`Replaced`] file's temporary path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leftover {
    /// It is opened for writing and truncated, so it must be writable.
    Truncated,
    /// It is removed first, which only its directory decides.
    Removed,
}

impl<'a> Replaced<'a> {
    /// The FIB journal, as `FibJournal::open` replaces it.
    pub(crate) fn fib_journal(path: &'a Path) -> Self {
        Self {
            path,
            temporary: crate::fib::journal::temporary_path(path),
            leftover: Leftover::Truncated,
        }
    }

    /// The planned-restart record, as `planned_restart::record` writes it.
    pub(crate) fn planned_restart_record(path: &'a Path) -> Self {
        Self::sidecar(path)
    }

    /// The sidecar, as `OwnerOnlyFile::replace` replaces it.
    pub(crate) fn sidecar(path: &'a Path) -> Self {
        Self {
            path,
            temporary: crate::owner_only_file::temporary_path(path),
            leftover: Leftover::Removed,
        }
    }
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
    if let Some(journal) = &paths.fib_journal {
        let at = subject("the FIB journal", journal.path);
        if journal.path == paths.config_file || journal.path == paths.sidecar.path {
            report.error(
                at.clone(),
                "is also the configuration file or the sidecar; each needs a file of its own",
            );
        }
        // `FibJournal::open` reads what a previous run recorded, then
        // replaces the file.
        match readable(journal.path, host).and_then(|()| replaceable(journal, host)) {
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

    if let Some(record) = &paths.planned_restart_record {
        check_planned_restart_record(paths, record, host, report);
    }

    if let Some(marker) = paths.restart_marker {
        check_restart_marker(paths, marker, host, report);
    }

    let at = subject("the sidecar", paths.sidecar.path);
    match host.state(paths.sidecar.path) {
        PathState::Directory { .. } | PathState::Other => {
            report.error(at, "exists but is not a file; remove it or move it aside");
        }
        PathState::Unreadable(why) => {
            report.error(at, format!("cannot be inspected: {why}"));
        }
        // A sidecar that cannot be read is reported by the read itself. Peers
        // added at run time are saved here, and the daemon runs without it,
        // so one that cannot be replaced is a warning.
        _ => {
            if let Err(why) = replaceable(&paths.sidecar, host) {
                report.warning(
                    at,
                    format!("{why}; peers and policy changes made over gRPC could not be saved"),
                );
            }
        }
    }
}

/// The planned-restart record (ADR-027).
///
/// Every start removes the record and the stop replaces it through its
/// temporary file, so neither may be another file the daemon uses: that file
/// would be deleted or overwritten. Paths are compared resolved
/// ([`Host::resolve`]), so a relative path, `..` or a symlinked directory
/// does not hide a collision. Checked whatever the setting, since the
/// removal happens whatever the setting.
///
/// A record that cannot be written is a warning, and only with the setting
/// on: the daemon then runs as with the setting off (F clear after every
/// restart, RFC 4724's default), which costs the restart gap but nothing
/// else, while refusing to start would stop every route this daemon
/// originates. Startup also tries the directory itself and reports the result
/// on `/readyz`.
fn check_planned_restart_record(
    paths: &Paths<'_>,
    record: &Replaced<'_>,
    host: &dyn Host,
    report: &mut Report,
) {
    let at = subject("the planned-restart record", record.path);
    let mut others = vec![
        ("the configuration file", paths.config_file.to_owned()),
        ("the sidecar", paths.sidecar.path.to_owned()),
        (
            "the sidecar's temporary file",
            paths.sidecar.temporary.clone(),
        ),
    ];
    if let Some(journal) = &paths.fib_journal {
        others.push(("the FIB journal", journal.path.to_owned()));
        others.push((
            "the FIB journal's temporary file",
            journal.temporary.clone(),
        ));
    }
    let mut collides = false;
    for (mine, path) in [
        ("the record", record.path),
        ("its temporary file", record.temporary.as_path()),
    ] {
        let resolved = host.resolve(path);
        for (what, other) in &others {
            if resolved == host.resolve(other) {
                collides = true;
                report.error(
                    at.clone(),
                    format!(
                        "{mine} ({}) is also {what}; every start removes the record and \
                         every planned stop replaces it, so it needs a file of its own",
                        path.display()
                    ),
                );
            }
        }
    }
    if collides {
        return;
    }
    // Never followed, removed or written by the daemon (ADR-027): each start
    // leaves it and reports it, so the setting cannot work while it is there.
    if host.is_symlink(record.path) {
        report.warning(
            at.clone(),
            "is a symlink. The daemon never follows it, removes it or writes through it, \
             so it is not a record: every start leaves it as it is, clears the Forwarding \
             State bit and reports planned_restart_record_not_a_file. Remove it, or set \
             [daemon] planned_restart_record to a path that is not a symlink",
        );
        return;
    }
    if !paths.forwarding_state_after_restart {
        return;
    }
    let usable = match host.state(record.path) {
        PathState::Directory { .. } | PathState::Other => {
            Err("exists but is not a file".to_owned())
        }
        PathState::Unreadable(why) => Err(format!("cannot be inspected: {why}")),
        _ => replaceable(record, host),
    };
    if let Err(why) = usable {
        report.warning(
            at,
            format!(
                "{why}, so forwarding_state_after_restart cannot take effect: every restart \
                 will clear the Forwarding State bit, as with the setting off. Make the \
                 directory writable by the daemon's user or set [daemon] \
                 planned_restart_record to a path in a directory it owns"
            ),
        );
    }
}

/// The restart marker (#531): the first start creates it in its directory.
/// A directory that is missing or not writable is a warning, not a refusal:
/// at run time the daemon then starts with restart detection unavailable (R
/// clear, `restart_detection_unavailable`), as ADR-027's amendment decides.
/// Writability is judged from the permission bits as seen by whoever runs
/// the check, and the service may run as another user.
///
/// The marker must not be any other file the daemon reads, writes or removes
/// (Codex review on #600): the planned-restart record, for one, is removed by
/// every start right after the marker is read or created, so a shared path
/// would consume the marker and make the next start a first start with
/// detection reported available. Paths are compared resolved
/// ([`Host::resolve`]: absolute, `..` and symlinked directories followed).
fn check_restart_marker(paths: &Paths<'_>, marker: &Path, host: &dyn Host, report: &mut Report) {
    let at = subject("the restart marker", marker);
    let mut others: Vec<(&str, PathBuf)> = vec![
        ("the configuration file", paths.config_file.to_owned()),
        ("the sidecar", paths.sidecar.path.to_owned()),
        (
            "the sidecar's temporary file",
            paths.sidecar.temporary.clone(),
        ),
    ];
    if let Some(journal) = &paths.fib_journal {
        others.push(("the FIB journal", journal.path.to_owned()));
        others.push((
            "the FIB journal's temporary file",
            journal.temporary.clone(),
        ));
    }
    if let Some(record) = &paths.planned_restart_record {
        others.push(("the planned-restart record", record.path.to_owned()));
        others.push((
            "the planned-restart record's temporary file",
            record.temporary.clone(),
        ));
    }
    if let Some(store) = paths.originated_store {
        others.push(("the originated-route store", store.to_owned()));
        others.push((
            "the originated-route store's compaction file",
            crate::originated_store::compacting_path(store),
        ));
        others.push((
            "the originated-route store's damaged copy",
            crate::originated_store::corrupt_path(store),
        ));
    }
    #[cfg(test)]
    if crate::daemon::mutants::active(crate::daemon::mutants::Mutant::MarkerCollisionUnchecked) {
        others.clear();
    }
    let resolved = host.resolve(marker);
    let mut collides = false;
    for (what, other) in &others {
        if resolved == host.resolve(other) {
            collides = true;
            report.error(
                at.clone(),
                format!(
                    "is also {what} ({}): the marker must be a file of its own, never removed \
                     or rewritten, or a restart can be taken for a first start. Set [daemon] \
                     restart_marker to a path no other setting uses",
                    other.display()
                ),
            );
        }
    }
    if collides {
        return;
    }
    let dir = parent_of(marker);
    let problem = match host.state(&dir) {
        PathState::Directory { writable: true } => None,
        PathState::Directory { writable: false } => {
            Some(format!("{} is not writable", dir.display()))
        }
        PathState::Missing => Some(format!("the directory {} does not exist", dir.display())),
        PathState::File { .. } | PathState::Other => {
            Some(format!("{} is not a directory", dir.display()))
        }
        PathState::Unreadable(why) => Some(format!("{} {why}", dir.display())),
    };
    if let Some(problem) = problem {
        report.warning(
            at,
            format!(
                "may not be creatable: {problem} (as checked by the user running this check; \
                 the service user may differ). If the daemon cannot create it, every start \
                 clears the Restart State bit and reports restart_detection_unavailable. Create \
                 the directory, writable by the daemon's user, on persistent storage"
            ),
        );
    }
}

/// Whether what is at `path`, if anything, can be read.
fn readable(path: &Path, host: &dyn Host) -> Result<(), String> {
    match host.state(path) {
        PathState::Missing | PathState::File { readable: true, .. } => Ok(()),
        PathState::File {
            readable: false, ..
        } => Err("cannot be read".to_owned()),
        PathState::Directory { .. } | PathState::Other => Err("is not a file".to_owned()),
        PathState::Unreadable(why) => Err(format!("cannot be inspected: {why}")),
    }
}

/// Whether the daemon could replace `file`, creating it if need be: a new
/// file at its temporary path, renamed over it.
fn replaceable(file: &Replaced<'_>, host: &dyn Host) -> Result<(), String> {
    let dir = parent_of(file.path);
    match host.state(&dir) {
        PathState::Directory { writable: true } => {}
        PathState::Directory { writable: false } => {
            return Err(format!(
                "cannot be written: {} is not writable (the file is replaced by renaming \
                 a new one over it)",
                dir.display()
            ));
        }
        PathState::Missing => {
            return Err(format!(
                "cannot be written: the directory {} does not exist",
                dir.display()
            ));
        }
        PathState::File { .. } | PathState::Other => {
            return Err(format!(
                "cannot be written: {} is not a directory",
                dir.display()
            ));
        }
        PathState::Unreadable(why) => {
            return Err(format!("cannot be written: {} {why}", dir.display()));
        }
    }
    let temporary = file.temporary.display();
    match host.state(&file.temporary) {
        PathState::Missing => Ok(()),
        PathState::File { writable, .. } if writable || file.leftover == Leftover::Removed => {
            Ok(())
        }
        PathState::File { .. } => Err(format!(
            "cannot be written: {temporary}, left by an interrupted write, is not writable; \
             remove it"
        )),
        PathState::Directory { .. } | PathState::Other => Err(format!(
            "cannot be written: {temporary} is in the way and is not a file; remove it"
        )),
        PathState::Unreadable(why) => Err(format!("cannot be written: {temporary} {why}")),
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
    const DIR_READ_ONLY: PathState = PathState::Directory { writable: false };
    const FILE_OK: PathState = PathState::File {
        readable: true,
        writable: true,
    };
    const FILE_READ_ONLY: PathState = PathState::File {
        readable: true,
        writable: false,
    };
    const FILE_WRITE_ONLY: PathState = PathState::File {
        readable: false,
        writable: true,
    };

    const JOURNAL: &str = "/var/lib/ironbgp/journal";

    fn run(fake: &Fake, journal: Option<&str>) -> Report {
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: Path::new("/etc/ironbgp/config.toml"),
                sidecar: Replaced::sidecar(Path::new("/etc/ironbgp/dynamic_peers.toml")),
                fib_journal: journal.map(|j| Replaced::fib_journal(Path::new(j))),
                planned_restart_record: None,
                forwarding_state_after_restart: false,
                restart_marker: None,
                originated_store: None,
            },
            fake,
            &mut report,
        );
        report
    }

    fn base() -> Fake {
        Fake::default().with("/etc/ironbgp", DIR_OK)
    }

    #[test]
    fn a_journal_that_can_be_created_or_replaced_is_fine() {
        let fake = base().with("/var/lib/ironbgp", DIR_OK);
        assert!(run(&fake, Some(JOURNAL)).issues().next().is_none());
        let existing = fake.with(JOURNAL, FILE_OK);
        assert!(run(&existing, Some(JOURNAL)).issues().next().is_none());
    }

    /// The journal is read, then replaced by renaming a new file over it, so a
    /// read-only journal in a writable directory is usable.
    #[test]
    fn a_read_only_journal_in_a_writable_directory_is_fine() {
        let fake = base()
            .with("/var/lib/ironbgp", DIR_OK)
            .with(JOURNAL, FILE_READ_ONLY);
        let report = run(&fake, Some(JOURNAL));
        assert!(report.issues().next().is_none(), "{report}");
    }

    #[test]
    fn a_journal_the_daemon_could_not_write_is_an_error() {
        let cases = [
            // Appendable, but the replacement cannot be created beside it.
            (
                base()
                    .with("/var/lib/ironbgp", DIR_READ_ONLY)
                    .with(JOURNAL, FILE_OK),
                "/var/lib/ironbgp is not writable",
            ),
            (
                base()
                    .with("/var/lib/ironbgp", DIR_OK)
                    .with(JOURNAL, FILE_WRITE_ONLY),
                "cannot be read",
            ),
            (
                base()
                    .with("/var/lib/ironbgp", DIR_OK)
                    .with(JOURNAL, DIR_OK),
                "is not a file",
            ),
            (base(), "the directory /var/lib/ironbgp does not exist"),
            (
                base().with("/var/lib/ironbgp", DIR_READ_ONLY),
                "/var/lib/ironbgp is not writable",
            ),
            (
                base().with("/var/lib/ironbgp", FILE_OK),
                "/var/lib/ironbgp is not a directory",
            ),
            // `rewrite` truncates a leftover `.new`, so it must be writable.
            (
                base()
                    .with("/var/lib/ironbgp", DIR_OK)
                    .with("/var/lib/ironbgp/journal.new", FILE_READ_ONLY),
                "journal.new, left by an interrupted write, is not writable",
            ),
            (
                base()
                    .with("/var/lib/ironbgp", DIR_OK)
                    .with("/var/lib/ironbgp/journal.new", DIR_OK),
                "journal.new is in the way",
            ),
        ];
        for (fake, expected) in cases {
            let report = run(&fake, Some(JOURNAL));
            let errors = report.error_lines();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains(expected), "{errors:?} / {expected}");
        }
    }

    #[test]
    fn a_writable_leftover_journal_replacement_is_fine() {
        let fake = base()
            .with("/var/lib/ironbgp", DIR_OK)
            .with("/var/lib/ironbgp/journal.new", FILE_OK);
        assert!(run(&fake, Some(JOURNAL)).is_valid());
    }

    #[test]
    fn no_journal_is_checked_when_routes_are_not_installed() {
        assert!(run(&base(), None).is_valid());
    }

    #[test]
    fn the_journal_may_not_be_another_file_of_the_daemon() {
        for shared in [
            "/etc/ironbgp/config.toml",
            "/etc/ironbgp/dynamic_peers.toml",
        ] {
            let report = run(&base(), Some(shared));
            assert!(
                report
                    .error_lines()
                    .iter()
                    .any(|e| e.contains("a file of its own")),
                "{shared}"
            );
        }
    }

    const RECORD: &str = "/etc/ironbgp/config.toml.planned-restart";

    fn run_record(fake: &Fake, record: &str, journal: Option<&str>) -> Report {
        run_record_with(fake, "/etc/ironbgp/config.toml", record, journal, true)
    }

    fn run_record_with(
        host: &dyn Host,
        config: &str,
        record: &str,
        journal: Option<&str>,
        setting: bool,
    ) -> Report {
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: Path::new(config),
                sidecar: Replaced::sidecar(Path::new("/etc/ironbgp/dynamic_peers.toml")),
                fib_journal: journal.map(|j| Replaced::fib_journal(Path::new(j))),
                planned_restart_record: Some(Replaced::planned_restart_record(Path::new(record))),
                forwarding_state_after_restart: setting,
                restart_marker: None,
                originated_store: None,
            },
            host,
            &mut report,
        );
        report
    }

    fn record_errors(report: &Report) -> Vec<String> {
        report
            .error_lines()
            .into_iter()
            .filter(|e| e.contains("planned-restart record") && e.contains("its own"))
            .collect()
    }

    /// Every start removes the record whatever the setting, so a collision
    /// is refused with the setting off too (Codex on #394). Writability is
    /// only worth a warning with the setting on.
    #[test]
    fn a_colliding_record_is_refused_with_the_setting_off_too() {
        let fake = base().with("/var/lib/ironbgp", DIR_OK);
        for shared in [
            "/etc/ironbgp/config.toml",
            "/etc/ironbgp/dynamic_peers.toml",
            JOURNAL,
        ] {
            let report = run_record_with(
                &fake,
                "/etc/ironbgp/config.toml",
                shared,
                Some(JOURNAL),
                false,
            );
            assert!(!record_errors(&report).is_empty(), "{shared}: {report}");
        }
        let unwritable = Fake::default().with("/etc/ironbgp", DIR_READ_ONLY);
        let report = run_record_with(&unwritable, "/etc/ironbgp/config.toml", RECORD, None, false);
        assert!(record_warnings(&report).is_empty(), "{report}");
    }

    /// The stop writes the record's temporary file first, so that file must
    /// not be another one either (Codex on #394).
    #[test]
    fn a_record_whose_temporary_file_is_another_file_is_refused() {
        let fake = base().with("/var/lib/ironbgp", DIR_OK);
        let cases = [
            // The configuration file itself.
            (
                "/etc/ironbgp/ironbgp.tmp",
                "/etc/ironbgp/ironbgp.record",
                None,
            ),
            // The sidecar's own temporary file.
            (
                "/etc/ironbgp/config.toml",
                "/etc/ironbgp/dynamic_peers.record",
                None,
            ),
            // The FIB journal.
            (
                "/etc/ironbgp/config.toml",
                "/var/lib/ironbgp/j.record",
                Some("/var/lib/ironbgp/j.tmp"),
            ),
        ];
        for (config, record, journal) in cases {
            let report = run_record_with(&fake, config, record, journal, true);
            let errors = record_errors(&report);
            assert_eq!(errors.len(), 1, "{record}: {report}");
            assert!(errors[0].contains("its temporary file"), "{}", errors[0]);
        }
    }

    /// Two spellings of the configuration file, through `..` and through a
    /// symlinked directory, are the same file (Codex on #394).
    #[cfg(unix)]
    #[test]
    fn a_record_that_is_the_config_file_by_another_spelling_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir_all(real.join("sub")).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let config = real.join("config.toml");
        fs::write(&config, "").unwrap();
        let spellings = [
            dir.path().join("link").join("config.toml"),
            real.join("sub").join("..").join("config.toml"),
        ];
        for record in spellings {
            let report = run_record_with(
                &OsHost,
                config.to_str().unwrap(),
                record.to_str().unwrap(),
                None,
                false,
            );
            assert_eq!(
                record_errors(&report).len(),
                1,
                "{}: {report}",
                record.display()
            );
        }
        // A different name in the same directory is not a collision.
        let report = run_record_with(
            &OsHost,
            config.to_str().unwrap(),
            real.join("config.toml.planned-restart").to_str().unwrap(),
            None,
            false,
        );
        assert!(record_errors(&report).is_empty(), "{report}");
    }

    fn record_warnings(report: &Report) -> Vec<String> {
        report
            .warning_lines()
            .into_iter()
            .filter(|w| w.contains("planned-restart record"))
            .collect()
    }

    #[test]
    fn a_record_in_a_writable_directory_is_fine() {
        assert!(run_record(&base(), RECORD, None).issues().next().is_none());
        let elsewhere = base().with("/var/lib/ironbgp", DIR_OK);
        let report = run_record(&elsewhere, "/var/lib/ironbgp/planned-restart", None);
        assert!(report.issues().next().is_none(), "{report}");
    }

    /// The case of a root-owned configuration directory: the setting would
    /// have no effect, which is said at startup rather than found after a
    /// restart. A warning, not a refusal: see `check_planned_restart_record`.
    #[test]
    fn a_record_that_cannot_be_written_is_a_warning_naming_the_way_out() {
        let cases = [
            (Fake::default().with("/etc/ironbgp", DIR_READ_ONLY), RECORD),
            (base(), "/nonexistent/planned-restart"),
            (base().with(RECORD, DIR_OK), RECORD),
            (base().with("/etc/ironbgp/config.toml.tmp", DIR_OK), RECORD),
        ];
        for (fake, record) in cases {
            let report = run_record(&fake, record, None);
            assert!(report.is_valid(), "{record}: {report}");
            let warnings = record_warnings(&report);
            assert_eq!(warnings.len(), 1, "{record}: {report}");
            assert!(
                warnings[0].contains("cannot take effect")
                    && warnings[0].contains("planned_restart_record"),
                "{}",
                warnings[0]
            );
        }
    }

    /// Every start removes the record, so it must not be another file.
    #[test]
    fn a_record_sharing_another_files_path_is_refused() {
        let fake = base().with("/var/lib/ironbgp", DIR_OK);
        for shared in [
            "/etc/ironbgp/config.toml",
            "/etc/ironbgp/dynamic_peers.toml",
            JOURNAL,
        ] {
            let report = run_record(&fake, shared, Some(JOURNAL));
            assert!(
                report
                    .error_lines()
                    .iter()
                    .any(|e| e.contains("planned-restart record") && e.contains("its own")),
                "{shared}: {report}"
            );
        }
    }

    #[test]
    fn a_sidecar_that_cannot_be_saved_is_only_a_warning() {
        let cases = [
            Fake::default().with("/etc/ironbgp", DIR_READ_ONLY),
            // Appendable is not enough: the replacement is made beside it.
            Fake::default()
                .with("/etc/ironbgp", DIR_READ_ONLY)
                .with("/etc/ironbgp/dynamic_peers.toml", FILE_OK),
            base().with("/etc/ironbgp/dynamic_peers.tmp", DIR_OK),
        ];
        for fake in cases {
            let report = run(&fake, None);
            assert!(report.is_valid(), "{report}");
            assert_eq!(report.warning_count(), 1, "{report}");
            assert!(report.warning_lines()[0].contains("could not be saved"));
        }
    }

    /// `OwnerOnlyFile::replace` writes a new file and renames it, and removes
    /// a leftover `.tmp` first: neither needs the old files to be writable.
    #[test]
    fn a_read_only_sidecar_or_leftover_in_a_writable_directory_can_be_saved() {
        let fake = base()
            .with("/etc/ironbgp/dynamic_peers.toml", FILE_READ_ONLY)
            .with("/etc/ironbgp/dynamic_peers.tmp", FILE_READ_ONLY);
        let report = run(&fake, None);
        assert!(report.issues().next().is_none(), "{report}");
    }

    #[test]
    fn a_sidecar_that_is_a_directory_is_an_error() {
        let fake = base().with("/etc/ironbgp/dynamic_peers.toml", DIR_OK);
        assert!(!run(&fake, None).is_valid());
    }

    /// On the real filesystem, the check agrees with what `FibJournal::open`
    /// and `OwnerOnlyFile::replace` actually do.
    #[cfg(unix)]
    mod real {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        use super::super::*;
        use crate::{fib::journal::FibJournal, owner_only_file::OwnerOnlyFile};

        fn mode(path: &Path, mode: u32) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        fn check(config_dir: &Path, journal: &Path) -> Report {
            let config = config_dir.join("config.toml");
            let sidecar = config_dir.join("dynamic_peers.toml");
            let mut report = Report::default();
            check_paths(
                &Paths {
                    config_file: &config,
                    sidecar: Replaced::sidecar(&sidecar),
                    fib_journal: Some(Replaced::fib_journal(journal)),
                    planned_restart_record: None,
                    forwarding_state_after_restart: false,
                    restart_marker: None,
                    originated_store: None,
                },
                &OsHost,
                &mut report,
            );
            report
        }

        /// Whether permission bits bind this process (they do not bind root).
        fn bits_bind(dir: &Path) -> bool {
            let probe = dir.join("probe");
            mode(dir, 0o500);
            let binds = fs::write(&probe, "").is_err();
            mode(dir, 0o700);
            let _ = fs::remove_file(probe);
            binds
        }

        #[test]
        fn a_read_only_journal_is_accepted_and_opens() {
            let dir = tempfile::tempdir().unwrap();
            let journal = dir.path().join("journal");
            fs::write(&journal, "").unwrap();
            mode(&journal, 0o400);
            let report = check(dir.path(), &journal);
            assert!(report.issues().next().is_none(), "{report}");
            FibJournal::open(&journal, "test").expect("the daemon can use it");
        }

        #[test]
        fn an_appendable_journal_in_a_read_only_directory_is_refused_and_fails() {
            let dir = tempfile::tempdir().unwrap();
            if !bits_bind(dir.path()) {
                return;
            }
            let journal = dir.path().join("journal");
            fs::write(&journal, "").unwrap();
            mode(dir.path(), 0o500);
            let report = check(dir.path(), &journal);
            let opened = FibJournal::open(&journal, "test");
            let saved = OwnerOnlyFile::new(dir.path().join("dynamic_peers.toml")).replace(b"");
            mode(dir.path(), 0o700);
            assert!(opened.is_err(), "FibJournal::open succeeded");
            assert!(saved.is_err(), "OwnerOnlyFile::replace succeeded");
            assert!(
                report
                    .error_lines()
                    .iter()
                    .any(|e| e.contains("is not writable")),
                "{report}"
            );
            assert!(
                report
                    .warning_lines()
                    .iter()
                    .any(|w| w.contains("could not be saved")),
                "{report}"
            );
        }
    }

    fn run_marker(fake: &Fake, marker: &str) -> Report {
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: Path::new("/etc/ironbgp/config.toml"),
                sidecar: Replaced::sidecar(Path::new("/etc/ironbgp/dynamic_peers.toml")),
                fib_journal: None,
                planned_restart_record: None,
                forwarding_state_after_restart: false,
                restart_marker: Some(Path::new(marker)),
                originated_store: None,
            },
            fake,
            &mut report,
        );
        report
    }

    /// #531: `check` warns, and does not refuse, when the restart marker's
    /// directory is missing or not writable, and says the service user may
    /// differ. A writable directory gives no warning.
    #[test]
    fn a_restart_marker_directory_that_cannot_be_written_is_a_warning() {
        const MARKER: &str = "/var/lib/ironbgpd/restart-marker";
        let report = run_marker(&base().with("/var/lib/ironbgpd", DIR_OK), MARKER);
        assert!(
            report.is_valid() && report.warnings().count() == 0,
            "{report}"
        );
        for (fake, why) in [
            (base(), "does not exist"),
            (
                base().with("/var/lib/ironbgpd", DIR_READ_ONLY),
                "is not writable",
            ),
            (
                base().with("/var/lib/ironbgpd", FILE_OK),
                "is not a directory",
            ),
        ] {
            let report = run_marker(&fake, MARKER);
            assert!(
                report.is_valid(),
                "{why}: a warning, not a refusal: {report}"
            );
            let warnings: Vec<String> = report.warnings().map(ToString::to_string).collect();
            assert_eq!(warnings.len(), 1, "{why}: {report}");
            assert!(
                warnings[0].contains("restart marker")
                    && warnings[0].contains(why)
                    && warnings[0].contains("the service user may differ"),
                "{why}: {}",
                warnings[0]
            );
        }
    }

    fn run_with_everything(fake: &dyn Host, marker: &Path) -> Report {
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: Path::new("/etc/ironbgp/config.toml"),
                sidecar: Replaced::sidecar(Path::new("/etc/ironbgp/dynamic_peers.toml")),
                fib_journal: Some(Replaced::fib_journal(Path::new(JOURNAL))),
                planned_restart_record: Some(Replaced::planned_restart_record(Path::new(
                    "/var/lib/ironbgp/planned-restart",
                ))),
                forwarding_state_after_restart: false,
                restart_marker: Some(marker),
                originated_store: Some(Path::new("/var/lib/ironbgp/originated")),
            },
            fake,
            &mut report,
        );
        report
    }

    /// Codex review on #600: the marker must be no other file the daemon
    /// reads, writes or removes. Every start removes the planned-restart
    /// record right after reading the marker, and the originated-route store
    /// is replaced or removed, so a shared path would consume the marker.
    /// One error per collision, naming the other file; a path of its own is
    /// fine.
    #[test]
    fn a_restart_marker_shared_with_another_file_is_refused() {
        let fake = base().with("/var/lib/ironbgp", DIR_OK);
        let ok = run_with_everything(&fake, Path::new("/var/lib/ironbgp/restart-marker"));
        assert!(ok.is_valid(), "{ok}");
        for (path, what) in [
            ("/etc/ironbgp/config.toml", "the configuration file"),
            ("/etc/ironbgp/dynamic_peers.toml", "the sidecar ("),
            (
                "/etc/ironbgp/dynamic_peers.tmp",
                "the sidecar's temporary file",
            ),
            (JOURNAL, "the FIB journal ("),
            (
                "/var/lib/ironbgp/journal.new",
                "the FIB journal's temporary file",
            ),
            (
                "/var/lib/ironbgp/planned-restart",
                "the planned-restart record (",
            ),
            (
                "/var/lib/ironbgp/planned-restart.tmp",
                "the planned-restart record's temporary file",
            ),
            (
                "/var/lib/ironbgp/originated",
                "the originated-route store (",
            ),
            (
                "/var/lib/ironbgp/originated.compacting",
                "the originated-route store's compaction file",
            ),
            (
                "/var/lib/ironbgp/originated.corrupt",
                "the originated-route store's damaged copy",
            ),
        ] {
            let report = run_with_everything(&fake, Path::new(path));
            let errors: Vec<String> = report.errors().map(ToString::to_string).collect();
            assert_eq!(errors.len(), 1, "{path}: {report}");
            assert!(
                errors[0].contains("restart marker")
                    && errors[0].contains(&format!("is also {what}")),
                "{path}: {}",
                errors[0]
            );
        }
    }

    /// The same file through a symlinked directory, on the real filesystem.
    #[cfg(unix)]
    #[test]
    fn a_restart_marker_shared_through_a_symlinked_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("state");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let record = real.join("planned-restart");
        let mut report = Report::default();
        check_paths(
            &Paths {
                config_file: &dir.path().join("config.toml"),
                sidecar: Replaced::sidecar(&dir.path().join("dynamic_peers.toml")),
                fib_journal: None,
                planned_restart_record: Some(Replaced::planned_restart_record(&record)),
                forwarding_state_after_restart: false,
                restart_marker: Some(&link.join("planned-restart")),
                originated_store: None,
            },
            &OsHost,
            &mut report,
        );
        assert!(
            report.errors().any(|e| e
                .to_string()
                .contains("is also the planned-restart record (")),
            "{report}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn negative_control_marker_collision_unchecked() {
        let _mutant = crate::daemon::mutants::activate(
            crate::daemon::mutants::Mutant::MarkerCollisionUnchecked,
        );
        for check in [
            a_restart_marker_shared_with_another_file_is_refused as fn(),
            a_restart_marker_shared_through_a_symlinked_directory_is_refused,
        ] {
            assert!(
                std::panic::catch_unwind(check).is_err(),
                "the check must catch it"
            );
        }
    }
}
