//! Everything that must be true of the configuration before the daemon does
//! anything: one function, [`prepare`], shared by `ironbgpd <config>` and
//! `ironbgpd check <config>` so that a dry run cannot pass what a start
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
    validation::{self, Host, Paths, Replaced, Report, Subject},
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
/// at the first. Decoding stops at its first error (a file that is not TOML,
/// a value of the wrong type, or an `md5_password` that cannot be constructed:
/// ADR-015 keeps `Md5Password` validated), since nothing else about the file
/// is then known; once it decodes, an invalid value does not hide the others.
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
                "{e}\nFix the file, replace it with a backup (ironbgpd sidecar restore), or \
                 move it aside to start without dynamic peers and stored policy changes."
            ),
        ),
    }
    cfg.sidecar_path = Some(store.path().to_path_buf());
    cfg.planned_restart_record = Some(
        cfg.daemon
            .planned_restart_record
            .clone()
            .unwrap_or_else(|| crate::planned_restart::beside_config(path)),
    );
    // No default (#531): validation requires it with Graceful Restart on.
    cfg.restart_marker.clone_from(&cfg.daemon.restart_marker);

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
            sidecar: Replaced::sidecar(store.path()),
            fib_journal: journal.map(Replaced::fib_journal),
            planned_restart_record: cfg
                .planned_restart_record
                .as_deref()
                .map(Replaced::planned_restart_record),
            forwarding_state_after_restart: cfg.daemon.forwarding_state_after_restart,
            restart_marker: cfg.restart_marker.as_deref(),
            removed_store: Some(&validation::removed_store(path)),
        },
        host,
        &mut report,
    );
    // Only Linux has routes to record. A journal that cannot be read at all is
    // reported above; one that is not a file is never opened here.
    if cfg!(target_os = "linux")
        && let Some(path) = journal.filter(|path| path.is_file())
        && let Err(e) = crate::fib::journal::check(path, &crate::fib::journal::kernel_scope())
        && e.kind() == std::io::ErrorKind::InvalidData
    {
        report.error(
            Subject::Other(format!("the FIB journal {}", path.display())),
            format!(
                "{e}. It may name routes a previous run left in the kernel, so it is neither \
                 replaced nor ignored. Start the version that wrote it, or remove those routes \
                 (`ip route show table all proto bgp`, and the same with `ip -6`, list all \
                 BGP routes) and then the file"
            ),
        );
    }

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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::validation::OsHost;

    /// With the limits whose absence is itself a warning (ADR-093).
    const BASE: &str = "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
                        max_originated_routes_v4 = 1000\nmax_originated_routes_v6 = 1000\n";

    /// A directory holding `config.toml` and, if given, the sidecar.
    fn site(config: &str, sidecar: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, config).unwrap();
        if let Some(sidecar) = sidecar {
            fs::write(dir.path().join("dynamic_peers.toml"), sidecar).unwrap();
        }
        (dir, path)
    }

    fn peer(address: &str, remote_as: u32) -> String {
        format!("[[peers]]\naddress = \"{address}\"\nremote_as = {remote_as}\n")
    }

    fn sidecar(peers: &[(&str, u32)]) -> String {
        let mut text = String::from("version = 1\n");
        for (address, remote_as) in peers {
            text.push_str(&peer(address, *remote_as));
        }
        text
    }

    fn refusal(path: &Path) -> Vec<String> {
        match prepare(path, &OsHost) {
            Err(Refused::Invalid { report, .. }) => report.error_lines(),
            Err(other) => panic!("refused for another reason: {other}"),
            Ok(_) => panic!("accepted"),
        }
    }

    #[test]
    fn a_good_configuration_is_prepared_without_touching_anything() {
        let (dir, path) = site(
            &format!("{BASE}{}", peer("192.0.2.1", 65002)),
            Some(&sidecar(&[("192.0.2.2", 65003)])),
        );
        let before = listing(dir.path());
        let prepared = prepare(&path, &OsHost).unwrap();
        assert_eq!(prepared.cfg.peers.len(), 2);
        assert_eq!(
            prepared.warnings.warning_count(),
            0,
            "{}",
            prepared.warnings
        );
        assert_eq!(
            before,
            listing(dir.path()),
            "no file was created or changed"
        );
    }

    /// Sorted names and sizes: enough to see a file made, removed or rewritten.
    fn listing(dir: &Path) -> Vec<(String, u64)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    e.metadata().unwrap().len(),
                )
            })
            .collect();
        files.sort();
        files
    }

    #[cfg(unix)]
    #[test]
    fn preparing_leaves_a_sidecars_mode_as_found() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, path) = site(BASE, Some(&sidecar(&[("192.0.2.2", 65003)])));
        let sidecar_path = dir.path().join("dynamic_peers.toml");
        fs::set_permissions(&sidecar_path, fs::Permissions::from_mode(0o644)).unwrap();
        prepare(&path, &OsHost).unwrap();
        let mode = fs::metadata(&sidecar_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "only a real start restricts it");
    }

    #[test]
    fn a_peer_the_file_names_twice_is_refused() {
        let config = format!(
            "{BASE}{}{}",
            peer("192.0.2.1", 65002),
            peer("192.0.2.1", 65003)
        );
        let (_dir, path) = site(&config, None);
        let errors = refusal(&path);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("defined more than once"), "{errors:?}");
    }

    /// PERSISTENCE.md: "The config file wins" over a saved peer of the same
    /// address, so the pair never becomes two sessions. The operator is told.
    #[test]
    fn a_peer_in_both_the_file_and_the_sidecar_is_one_peer_and_a_warning() {
        let (_dir, path) = site(
            &format!("{BASE}{}", peer("192.0.2.1", 65002)),
            Some(&sidecar(&[("192.0.2.1", 64999)])),
        );
        let prepared = prepare(&path, &OsHost).unwrap();
        assert_eq!(prepared.cfg.peers.len(), 1);
        assert_eq!(prepared.cfg.peers[0].remote_as, 65002);
        let warnings: Vec<_> = prepared
            .warnings
            .warnings()
            .map(ToString::to_string)
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("has no effect"), "{warnings:?}");
    }

    /// ADR-015: a runtime peer is promoted into the file without an outage.
    /// While both name it, the file's settings are used, a stored restriction
    /// still applies, and the sidecar is left alone; once the file stops
    /// naming it, the saved entry and its restriction take effect again.
    #[test]
    fn a_saved_peer_promoted_into_the_file_and_removed_again_is_restored() {
        let saved = "version = 1\n[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 64999\n\
                     import_default = \"accept\"\n\
                     [[policy]]\naddress = \"192.0.2.1\"\ndirection = \"import\"\n\
                     action = \"reject\"\nbase_ipv4 = \"accept\"\nbase_ipv6 = \"accept\"\n";
        let promoted = format!(
            "{BASE}{}import_default = \"accept\"\n",
            peer("192.0.2.1", 65002)
        );
        let (dir, path) = site(&promoted, Some(saved));
        let sidecar_path = dir.path().join("dynamic_peers.toml");

        // Promoted, and started twice: one peer, the file's, restricted.
        for _start in 0..2 {
            let prepared = prepare(&path, &OsHost).unwrap();
            assert_eq!(prepared.cfg.peers.len(), 1);
            let peer = &prepared.cfg.peers[0];
            assert_eq!(peer.remote_as, 65002, "the file's settings are used");
            assert!(
                matches!(peer.import_default, Some(config::ImportDefault::Reject)),
                "the stored restriction still applies"
            );
            assert!(prepared.cfg.restored.dynamic_peers.is_empty());
            assert!(
                prepared
                    .warnings
                    .warnings()
                    .any(|w| w.to_string().contains("has no effect")),
                "{}",
                prepared.warnings
            );
            assert_eq!(fs::read_to_string(&sidecar_path).unwrap(), saved);
        }

        // Removed from the file: the saved entry is the peer again.
        fs::write(&path, BASE).unwrap();
        let prepared = prepare(&path, &OsHost).unwrap();
        assert_eq!(prepared.cfg.peers.len(), 1);
        let peer = &prepared.cfg.peers[0];
        assert_eq!(peer.remote_as, 64999);
        assert!(prepared.cfg.restored.dynamic_peers.contains(&peer.address));
        assert!(
            matches!(peer.import_default, Some(config::ImportDefault::Reject)),
            "the stored restriction is restored with it"
        );
        assert_eq!(
            prepared.warnings.warning_count(),
            0,
            "{}",
            prepared.warnings
        );
    }

    /// A saved peer is held to the rules of today's file, and the error says
    /// which file holds it.
    #[test]
    fn a_saved_peer_that_breaks_a_rule_stops_the_start_and_names_the_sidecar() {
        let (_dir, path) = site(BASE, Some(&sidecar(&[("192.0.2.2", 23456)])));
        let errors = refusal(&path);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("AS_TRANS"), "{errors:?}");
        assert!(errors[0].contains("from the sidecar"), "{errors:?}");
        assert!(errors[0].contains("dynamic_peers.toml"), "{errors:?}");
    }

    #[test]
    fn a_damaged_sidecar_is_reported_with_the_other_errors() {
        let config = format!("{BASE}hold_time = 2\n");
        let (_dir, path) = site(&config, Some("this is not a sidecar ["));
        let errors = refusal(&path);
        assert!(errors.iter().any(|e| e.contains("hold_time")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.contains("saved state")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_management_listener_that_needs_authentication_is_reported_with_the_rest() {
        let config =
            format!("{BASE}hold_time = 1\n[daemon.management]\naddress = \"192.0.2.10\"\n");
        let (_dir, path) = site(&config, None);
        let errors = refusal(&path);
        assert!(
            errors.iter().any(|e| e.contains("[daemon.management]")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e.contains("hold_time")), "{errors:?}");
    }

    #[test]
    fn an_unwritable_journal_directory_is_reported() {
        let config = format!("{BASE}fib_journal = \"/nonexistent-dir/journal\"\n");
        let (_dir, path) = site(&config, None);
        let errors = refusal(&path);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("does not exist"), "{errors:?}");
        // Not installing routes, the journal is not needed.
        let config = format!("{config}fib_install = false\n");
        fs::write(&path, config).unwrap();
        assert!(prepare(&path, &OsHost).is_ok());
    }

    #[test]
    fn a_file_that_is_not_a_configuration_stops_everything_else() {
        // Not TOML, and TOML whose values are not of the field's type.
        for config in [
            "[daemon\n",
            "[daemon]\nlocal_as = \"x\"\nbgp_id = \"10.0.0.1\"\n",
            "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0\"\n",
        ] {
            let (_dir, path) = site(config, None);
            assert!(
                matches!(prepare(&path, &OsHost), Err(Refused::Unparseable { .. })),
                "{config:?}"
            );
        }
        assert!(matches!(
            prepare(Path::new("/nonexistent/config.toml"), &OsHost),
            Err(Refused::Unreadable { .. })
        ));
    }

    /// A value of the right type that breaks a rule is an *invalid* file, not
    /// an unparseable one, so it does not hide the file's other problems.
    /// Each expectation is the clause's own: a zero BGP Identifier (RFC 6286
    /// §2.1, "a 4-octet, unsigned, non-zero integer"), AS 0 for this speaker
    /// and for a peer (RFC 7607 §2, "A router MUST NOT initiate a connection
    /// claiming to be AS 0"), a Hold Time of 1 (RFC 4271 §4.2, "MUST be either
    /// zero or at least three seconds"), and fib_required without fib_install.
    #[test]
    fn a_well_formed_value_that_breaks_a_rule_is_reported_with_the_rest() {
        let config = "[daemon]\nlocal_as = 0\nbgp_id = \"0.0.0.0\"\nhold_time = 1\n\
                      fib_required = true\nfib_install = false\n\
                      [[peers]]\naddress = \"192.0.2.1\"\nremote_as = 0\n";
        let (_dir, path) = site(config, None);
        let errors = refusal(&path);
        for expected in [
            "[daemon] bgp_id",
            "[daemon] local_as",
            "[daemon] hold_time",
            "[daemon] fib_required",
            "192.0.2.1 remote_as",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{expected:?} missing from {errors:?}"
            );
        }
        assert_eq!(errors.len(), 5, "{errors:?}");
    }

    /// The parse error must not quote the line, which may hold a password.
    #[test]
    fn a_parse_error_does_not_repeat_the_file() {
        let (_dir, path) = site(
            &format!("{BASE}md5_password_typo = \"hunter2\" nonsense\n"),
            None,
        );
        let Err(refused) = prepare(&path, &OsHost) else {
            panic!("accepted")
        };
        assert!(!refused.to_string().contains("hunter2"), "{refused}");
    }
}
