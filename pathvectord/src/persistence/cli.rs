//! `pathvectord sidecar ...`: checking, backing up and restoring the
//! dynamic-peer sidecar without a running daemon.
//!
//! These are offline file operations rather than management RPCs because the
//! sidecar holds TCP MD5 passwords.

use std::{fmt::Write as _, path::Path};

use super::{
    format::{self, Contents},
    store::DynamicPeerStore,
};
use crate::owner_only_file::OwnerOnlyFile;

const USAGE: &str = "usage: pathvectord sidecar check   <config.toml>
       pathvectord sidecar export  <config.toml> <backup-file>
       pathvectord sidecar restore <config.toml> <backup-file>";

/// Runs the subcommand given by the arguments after `sidecar`. Returns what to
/// print, or what went wrong.
pub(crate) fn run(args: &[String]) -> Result<String, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["check", config] => check(&sidecar_of(config)?),
        ["export", config, backup] => export(&sidecar_of(config)?, Path::new(backup)),
        ["restore", config, backup] => restore(&sidecar_of(config)?, Path::new(backup)),
        _ => Err(USAGE.to_owned()),
    }
}

/// The sidecar beside `config`, which must exist: a mistyped path must not
/// look like a daemon with no dynamic peers.
fn sidecar_of(config: &str) -> Result<DynamicPeerStore, String> {
    let config = Path::new(config);
    if !config.is_file() {
        return Err(format!("{}: no such config file", config.display()));
    }
    Ok(DynamicPeerStore::beside_config(config))
}

fn describe(contents: &Contents) -> String {
    let addresses: Vec<String> = contents
        .peers
        .iter()
        .map(|p| p.address.to_string())
        .collect();
    let mut said = match addresses.len() {
        0 => "no dynamic peers".to_owned(),
        n => format!("{n} dynamic peer(s): {}", addresses.join(", ")),
    };
    let policies: Vec<String> = contents
        .policies
        .iter()
        .map(|p| format!("{} {} {}", p.address, p.direction, p.action))
        .collect();
    if policies.is_empty() {
        said.push_str("; no stored policy changes");
    } else {
        // Writing to a `String` cannot fail.
        let _ = write!(
            said,
            "; {} stored policy change(s): {}",
            policies.len(),
            policies.join(", ")
        );
    }
    said
}

fn check(store: &DynamicPeerStore) -> Result<String, String> {
    let path = store.path().display();
    match store.read().map_err(|e| format!("{path}: {e}"))? {
        None => Ok(format!("{path}: not present, nothing saved")),
        Some(sidecar) => Ok(format!(
            "{path}: ok, {}, {}",
            sidecar.version,
            describe(&sidecar.contents)
        )),
    }
}

/// Writes the saved state to `backup`, which must not exist, in the current
/// format. Safe while the daemon runs, since the sidecar is replaced
/// atomically.
fn export(store: &DynamicPeerStore, backup: &Path) -> Result<String, String> {
    let contents = store
        .read()
        .map_err(|e| format!("{}: {e}", store.path().display()))?
        .map_or_else(Contents::default, |sidecar| sidecar.contents);
    let text = format::encode(&contents).map_err(|e| e.to_string())?;
    OwnerOnlyFile::new(backup.to_path_buf())
        .create(text.as_bytes())
        .map_err(|e| format!("{}: cannot create it: {e}", backup.display()))?;
    Ok(format!(
        "{}: exported {}. It holds any TCP MD5 passwords in clear text.",
        backup.display(),
        describe(&contents)
    ))
}

/// Replaces the sidecar with what `backup` holds, whatever is there now, so
/// that it also recovers from a corrupt file. `backup` is checked first.
fn restore(store: &DynamicPeerStore, backup: &Path) -> Result<String, String> {
    let contents = DynamicPeerStore::new(backup.to_path_buf())
        .read()
        .map_err(|e| format!("{}: {e}", backup.display()))?
        .ok_or_else(|| format!("{}: no such file", backup.display()))?
        .contents;
    store
        .replace_all(&contents)
        .map_err(|e| format!("{}: {e}", store.path().display()))?;
    Ok(format!(
        "{}: restored {}. pathvectord loads it at its next start.",
        store.path().display(),
        describe(&contents)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = "[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65001\n";

    struct Dir(tempfile::TempDir);

    impl Dir {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), "").unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> String {
            self.0.path().join(name).to_str().unwrap().to_owned()
        }

        fn run(&self, command: &str, backup: Option<&str>) -> Result<String, String> {
            let mut args = vec![command.to_owned(), self.path("config.toml")];
            args.extend(backup.map(|name| self.path(name)));
            run(&args)
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.path(name), text).unwrap();
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.path(name)).unwrap()
        }
    }

    #[test]
    fn export_then_restore_brings_the_peers_back() {
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", ENTRY);

        dir.run("export", Some("backup.toml")).unwrap();
        assert!(dir.read("backup.toml").starts_with("version = 1\n"));

        dir.write("dynamic_peers.toml", "version = 1\npeers = []\n");
        let said = dir.run("restore", Some("backup.toml")).unwrap();
        assert!(said.contains("192.0.2.1"), "{said}");
        assert_eq!(dir.read("dynamic_peers.toml"), dir.read("backup.toml"));
        assert!(
            dir.run("check", None)
                .unwrap()
                .contains("ok, version 1, 1 dynamic peer(s)")
        );
    }

    #[test]
    fn a_backup_carries_stored_policy_changes() {
        let dir = Dir::new();
        dir.write(
            "dynamic_peers.toml",
            "version = 1\npeers = []\n[[policy]]\naddress = \"192.0.2.1\"\n\
             direction = \"export\"\naction = \"reject\"\nbase_ipv4 = \"accept\"\n\
             base_ipv6 = \"accept\"\n",
        );
        let said = dir.run("export", Some("backup.toml")).unwrap();
        assert!(said.contains("192.0.2.1 export reject"), "{said}");

        dir.write("dynamic_peers.toml", "version = 1\npeers = []\n");
        dir.run("restore", Some("backup.toml")).unwrap();
        let said = dir.run("check", None).unwrap();
        assert!(said.contains("192.0.2.1 export reject"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn a_backup_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", ENTRY);
        dir.run("export", Some("backup.toml")).unwrap();
        let mode = std::fs::metadata(dir.path("backup.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[test]
    fn export_does_not_overwrite_anything() {
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", ENTRY);
        dir.write("backup.toml", "keep me");

        assert!(dir.run("export", Some("backup.toml")).is_err());
        assert!(dir.run("export", Some("dynamic_peers.toml")).is_err());

        assert_eq!(dir.read("backup.toml"), "keep me");
        assert_eq!(dir.read("dynamic_peers.toml"), ENTRY);
    }

    /// A refused backup leaves the sidecar alone.
    #[test]
    fn restore_refuses_a_bad_backup() {
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", ENTRY);
        dir.write("newer.toml", "version = 2\npeers = []\n");
        dir.write("corrupt.toml", "peers = [");

        for backup in ["newer.toml", "corrupt.toml", "missing.toml"] {
            assert!(dir.run("restore", Some(backup)).is_err(), "{backup}");
            assert_eq!(dir.read("dynamic_peers.toml"), ENTRY, "{backup}");
        }
    }

    #[test]
    fn restore_replaces_a_corrupt_sidecar() {
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", "peers = [");
        dir.write("backup.toml", ENTRY);

        assert!(dir.run("check", None).is_err());
        dir.run("restore", Some("backup.toml")).unwrap();
        dir.run("check", None).unwrap();
    }

    #[test]
    fn check_does_not_change_the_file() {
        let dir = Dir::new();
        dir.write("dynamic_peers.toml", ENTRY);
        let said = dir.run("check", None).unwrap();
        assert!(said.contains("unversioned"), "{said}");
        assert_eq!(dir.read("dynamic_peers.toml"), ENTRY);
    }

    #[test]
    fn a_mistyped_config_path_is_an_error() {
        let dir = Dir::new();
        let args = ["check".to_owned(), dir.path("confg.toml")];
        assert!(run(&args).unwrap_err().contains("no such config file"));
        assert!(run(&[]).unwrap_err().starts_with("usage:"));
    }
}
