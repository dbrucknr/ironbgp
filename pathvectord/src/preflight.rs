//! Everything that must be true of the configuration before the daemon does
//! anything: one function, [`prepare`], shared by `pathvectord <config>` and
//! `pathvectord check <config>` so that a dry run cannot pass what a start
//! would refuse.
//!
//! It reads the configuration file, the sidecar and the files named in them,
//! and inspects (never creates, writes or removes) the paths the daemon will
//! write. It binds no socket, spawns no task and changes no file.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::{
    config::{self, Config},
    management::ManagementListener,
    persistence::{self, DynamicPeerStore, RestoreReport},
    validation::{self, Host, Paths, Report, Subject},
};

/// A configuration that may be started.
pub(crate) struct Prepared {
    /// The file's configuration with the sidecar's peers and policy changes
    /// applied.
    pub(crate) cfg: Config,
    pub(crate) management: ManagementListener,
    /// The sidecar. Its mode is left as it was found; a start restricts it.
    pub(crate) store: DynamicPeerStore,
    /// What is worth knowing though nothing stops the daemon.
    pub(crate) warnings: Report,
    /// How many peers and stored policy changes the sidecar held.
    pub(crate) saved: (usize, usize),
}

/// Why the configuration cannot be started.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The file cannot be read.
    Unreadable { path: PathBuf, why: String },
    /// The file is not a configuration at all, so nothing else is known about it.
    Unparseable { path: PathBuf, why: String },
    /// Every reason it cannot be started, and the warnings alongside.
    Invalid { path: PathBuf, report: Report },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, why } => {
                write!(f, "failed to read {}: {why}", path.display())
            }
            Self::Unparseable { path, why } => {
                write!(f, "failed to parse config {}: {why}", path.display())
            }
            Self::Invalid { path, report } => {
                let errors = report.error_count();
                write!(
                    f,
                    "invalid config {}: {errors} error{}\n{report}",
                    path.display(),
                    if errors == 1 { "" } else { "s" }
                )
            }
        }
    }
}

impl std::error::Error for Refused {}

/// Reads and validates the configuration at `path`.
///
/// # Errors
///
/// [`Refused`], carrying every problem that could be found without stopping
/// at the first: a file that does not parse stops everything, since nothing
/// else about it is known, but an invalid value does not hide the others.
pub(crate) fn prepare(path: &Path, host: &dyn Host) -> Result<Prepared, Refused> {
    let text = std::fs::read_to_string(path).map_err(|e| Refused::Unreadable {
        path: path.to_owned(),
        why: e.to_string(),
    })?;
    let mut cfg: Config = toml::from_str(&text).map_err(|e| Refused::Unparseable {
        path: path.to_owned(),
        // Not `{e}`: toml's Display quotes the source line, which can hold an
        // md5_password.
        why: config::describe_toml_error(&e, Some(&text)),
    })?;

    let mut report = Report::default();
    let config_dir = path.parent().unwrap_or(Path::new(".")).to_owned();

    let management =
        match ManagementListener::load(&cfg.daemon.management, cfg.daemon.grpc_port, &config_dir) {
            Ok(management) => Some(management),
            Err(e) => {
                report.error(Subject::Other("[daemon.management]".into()), e.to_string());
                None
            }
        };

    cfg.daemon.fib_journal.get_or_insert_with(|| {
        let mut journal = std::ffi::OsString::from(path);
        journal.push(".fib-journal");
        journal.into()
    });

    // Dynamic peers and policy changes are saved beside the config file. A
    // file that exists but cannot be used stops the start: running without it
    // would silently undo an operator's change, a restriction included.
    let store = DynamicPeerStore::beside_config(path);
    let mut saved = (0, 0);
    match store.contents() {
        Ok(contents) => {
            saved = (contents.peers.len(), contents.policies.len());
            let restored = persistence::restore(&mut cfg, contents);
            report.extend(restore_notes(&restored));
        }
        Err(e) => report.error(
            Subject::Other(format!("the saved state in {}", store.path().display())),
            format!(
                "{e}\nFix the file, replace it with a backup (pathvectord sidecar restore), or \
                 move it aside to start without dynamic peers and stored policy changes."
            ),
        ),
    }
    cfg.sidecar_path = Some(store.path().to_path_buf());

    // The file's peers and the sidecar's, together: the daemon will run the
    // union, so that is what must hold.
    let mut found = cfg.validate();
    let origin = format!("the sidecar {}", store.path().display());
    found.mark_origin(|a| cfg.restored.dynamic_peers.contains(&a), &origin);
    report.extend(found);

    let journal = if cfg.daemon.fib_install {
        cfg.daemon.fib_journal.as_deref()
    } else {
        None
    };
    validation::check_paths(
        &Paths {
            config_file: path,
            sidecar: store.path(),
            fib_journal: journal,
        },
        host,
        &mut report,
    );

    match management {
        Some(management) if report.is_valid() => Ok(Prepared {
            cfg,
            management,
            store,
            warnings: report,
            saved,
        }),
        _ => Err(Refused::Invalid {
            path: path.to_owned(),
            report,
        }),
    }
}

/// Where the sidecar and the config file disagree.
fn restore_notes(restored: &RestoreReport) -> Report {
    let mut report = Report::default();
    for &address in &restored.shadowed {
        report.warning(
            Subject::Peer {
                address,
                field: "address",
            },
            "the sidecar's entry for this peer has no effect: the config file names the \
             peer too and its settings are used",
        );
    }
    for (address, direction, in_force) in &restored.redefined {
        report.warning(
            Subject::Peer {
                address: *address,
                field: "import_default/export_default",
            },
            format!(
                "the config file's {direction} value changed since a policy change was \
                 stored; where the two disagree reject wins. In force: {in_force}"
            ),
        );
    }
    for (address, direction) in &restored.orphaned {
        report.warning(
            Subject::Peer {
                address: *address,
                field: "stored policy",
            },
            format!(
                "a stored {direction} policy change is for a peer that nothing defines; it \
                 is kept and applies if the peer is defined again (ClearStoredPolicy \
                 removes it)"
            ),
        );
    }
    report
}
