//! The dynamic-peer sidecar file.

use std::{
    fmt, io,
    net::IpAddr,
    path::{Path, PathBuf},
};

use super::format::{self, FormatError, Sidecar};
use crate::{config::PeerConfig, owner_only_file::OwnerOnlyFile};

/// Why the sidecar could not be read or written.
#[derive(Debug)]
pub(crate) enum StoreError {
    Read(io::Error),
    Format(FormatError),
    Write(io::Error),
    /// The blocking task doing the write did not finish.
    Task(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "cannot read it: {e}"),
            Self::Format(e) => e.fmt(f),
            Self::Write(e) => write!(f, "cannot write it: {e}"),
            Self::Task(e) => write!(f, "the write did not finish: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Saves dynamically added peers so that they survive daemon restarts.
///
/// The sidecar lives next to the static config file. Every write replaces it
/// atomically and flushes it to disk (see [`OwnerOnlyFile::replace`]), so
/// after a crash or power loss it holds either the old peers or the new ones.
///
/// A file that cannot be read or is not a sidecar this build can honour in
/// full is never overwritten, and startup refuses it.
///
/// The file holds TCP MD5 passwords in clear text, so it is an
/// [`OwnerOnlyFile`]: every write produces a new file with mode 0600, and
/// [`load`](Self::load) removes group and other access from an existing one.
#[derive(Clone)]
pub(crate) struct DynamicPeerStore {
    file: OwnerOnlyFile,
}

impl DynamicPeerStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            file: OwnerOnlyFile::new(path),
        }
    }

    /// The sidecar belonging to the config file at `config`.
    pub(crate) fn beside_config(config: &Path) -> Self {
        Self::new(config.with_file_name("dynamic_peers.toml"))
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Reads the file without changing it. `None` if there is none, which is
    /// how a daemon that never had a dynamic peer looks.
    pub(crate) fn read(&self) -> Result<Option<Sidecar>, StoreError> {
        let text = match std::fs::read_to_string(self.path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(StoreError::Read(e)),
        };
        format::decode(&text).map(Some).map_err(StoreError::Format)
    }

    /// The saved peers, for startup.
    ///
    /// Also removes any group and other access from the file, which older
    /// versions created with the process umask.
    ///
    /// # Errors
    ///
    /// The file exists but cannot be used. The daemon must not start: it would
    /// run without peers an operator added.
    pub(crate) fn load(&self) -> Result<Vec<PeerConfig>, StoreError> {
        let read = self.read();
        // After the read, so that it can never be the cause of a failed one.
        self.restrict_access();
        Ok(read?.map_or_else(Vec::new, |sidecar| sidecar.peers))
    }

    fn restrict_access(&self) {
        let path = self.path().display();
        match self.file.restrict() {
            Ok(None) => {}
            Ok(Some(change)) => tracing::warn!(
                %path,
                "dynamic peer sidecar was accessible to other users; its mode \
                 is changed from {} to {}",
                change.from,
                change.to
            ),
            Err(e) => tracing::warn!(
                %path,
                "dynamic peer sidecar may be readable by other users and its \
                 mode could not be changed: {e}"
            ),
        }
    }

    /// Replaces the whole sidecar with `peers`, without reading it.
    pub(crate) fn replace_all(&self, peers: &[PeerConfig]) -> Result<(), StoreError> {
        let text = format::encode(peers).map_err(StoreError::Format)?;
        self.file
            .replace(text.as_bytes())
            .map_err(StoreError::Write)
    }

    /// Saves `peer`, replacing any entry for its address.
    pub(crate) async fn upsert(&self, peer: PeerConfig) -> Result<(), StoreError> {
        self.modify(move |peers| {
            peers.retain(|p| p.address != peer.address);
            peers.push(peer);
            true
        })
        .await
    }

    /// Takes the entry for `address` out, if there is one.
    pub(crate) async fn remove(&self, address: IpAddr) -> Result<(), StoreError> {
        self.modify(move |peers| {
            let before = peers.len();
            peers.retain(|p| p.address != address);
            peers.len() != before
        })
        .await
    }

    /// Reads, applies `change` and, if it returns true, writes back. Runs on a
    /// blocking thread: the flushes can take milliseconds.
    async fn modify(
        &self,
        change: impl FnOnce(&mut Vec<PeerConfig>) -> bool + Send + 'static,
    ) -> Result<(), StoreError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut peers = store.read()?.map_or_else(Vec::new, |sidecar| sidecar.peers);
            if change(&mut peers) {
                store.replace_all(&peers)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Task(e.to_string()))?
    }
}

/// Reports a change to `peer` that is in effect but was not saved.
///
/// The management API has answered by now, so the log and the counter are the
/// only way an operator learns of it
/// (<https://github.com/dbrucknr/pathvector/issues/182>).
pub(crate) fn report_unsaved_change(peer: IpAddr, saved: Result<(), StoreError>) {
    if let Err(e) = saved {
        crate::metrics::on_sidecar_write_failure();
        tracing::error!(
            %peer,
            "the change to this dynamic peer is in effect but is NOT saved and \
             will be undone by a restart; dynamic peer sidecar: {e}"
        );
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
