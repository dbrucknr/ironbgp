//! The dynamic-peer sidecar file.

use std::{
    fmt, io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{
    format::{self, Contents, FormatError, Sidecar},
    policy::{Direction, StoredPolicy},
};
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

/// Saves dynamically added peers and policy changes so that they survive daemon
/// restarts.
///
/// The sidecar lives next to the static config file. Every write replaces it
/// atomically and flushes it to disk (see [`OwnerOnlyFile::replace`]), so
/// after a crash or power loss it holds either the old state or the new. A
/// write that is reported as failed is not left in place for the next start.
///
/// A file that cannot be read or is not a sidecar this build can honour in
/// full is never overwritten by the daemon, and startup refuses it.
///
/// The file holds TCP MD5 passwords in clear text, so it is an
/// [`OwnerOnlyFile`]: every write produces a new file with mode 0600, and
/// [`restrict_access`](Self::restrict_access) removes group and other access from an
/// existing one; a start calls it after the configuration has been validated.
///
/// Clones share one write lock.
#[derive(Clone)]
pub(crate) struct DynamicPeerStore {
    file: OwnerOnlyFile,
    writing: Arc<Mutex<()>>,
}

/// What removing a peer takes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Removal {
    /// The saved peer entry and the peer's stored policies, in one write.
    PeerAndPolicies,
    /// Only a saved peer entry. For a peer the config file names: its removal
    /// does not last, so neither does anything it would take away.
    PeerOnly,
}

/// The right to change the sidecar, held by one caller at a time. Holding it
/// across a check, a write and the change to running state keeps those three
/// from interleaving with another change.
pub(crate) struct Writer {
    store: DynamicPeerStore,
    /// Shared with the write in progress, which outlives a dropped caller.
    held: Arc<OwnedMutexGuard<()>>,
}

impl DynamicPeerStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self::on(OwnerOnlyFile::new(path))
    }

    pub(crate) fn on(file: OwnerOnlyFile) -> Self {
        Self {
            file,
            writing: Arc::default(),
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
    /// how a daemon that never saved anything looks.
    pub(crate) fn read(&self) -> Result<Option<Sidecar>, StoreError> {
        let text = match std::fs::read_to_string(self.path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(StoreError::Read(e)),
        };
        format::decode(&text).map(Some).map_err(StoreError::Format)
    }

    /// The saved state, without changing the file. What `ironbgpd check`
    /// and the validation before startup read. A start then calls
    /// [`restrict_access`](Self::restrict_access).
    pub(crate) fn contents(&self) -> Result<Contents, StoreError> {
        Ok(self
            .read()?
            .map_or_else(Contents::default, |sidecar| sidecar.contents))
    }

    /// The saved state, for startup.
    ///
    /// Also removes any group and other access from the file, which older
    /// versions created with the process umask.
    ///
    /// # Errors
    ///
    /// The file exists but cannot be used. The daemon must not start: it would
    /// run without peers an operator added, or without restrictions an
    /// operator set.
    #[cfg(test)]
    pub(crate) fn load(&self) -> Result<Contents, StoreError> {
        let contents = self.contents();
        // After the read, so that it can never be the cause of a failed one.
        self.restrict_access();
        contents
    }

    /// Removes any group and other access from the file. A no-op if it does
    /// not exist.
    pub(crate) fn restrict_access(&self) {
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

    /// Replaces the whole sidecar, without reading it as a sidecar.
    pub(crate) fn replace_all(&self, contents: &Contents) -> Result<(), StoreError> {
        let text = format::encode(contents).map_err(StoreError::Format)?;
        // `Some(None)` is "no file"; `None` is "cannot tell".
        let current = || match std::fs::read(self.path()) {
            Ok(bytes) => Some(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
            Err(_) => None,
        };
        let before = current();
        let Err(e) = self.file.replace(text.as_bytes()) else {
            return Ok(());
        };
        // A failure after the rename leaves the new contents in place. Put the
        // old ones back, so that a change reported as failed is not applied by
        // the next start.
        if let Some(before) = before
            && current().as_ref() != Some(&before)
        {
            // Its own flush may fail too; what matters is what is there after.
            let _ = match &before {
                Some(old) => self.file.replace(old),
                None => std::fs::remove_file(self.path()),
            };
            if current().as_ref() != Some(&before) {
                tracing::error!(
                    path = %self.path().display(),
                    "a failed write could not be undone: the sidecar may hold a change \
                     that was reported as failed"
                );
            }
        }
        Err(StoreError::Write(e))
    }

    /// Waits for the right to change the sidecar.
    pub(crate) async fn writer(&self) -> Writer {
        Writer {
            store: self.clone(),
            held: Arc::new(Arc::clone(&self.writing).lock_owned().await),
        }
    }
}

impl Writer {
    /// Saves `peer`, replacing any entry for its address.
    pub(crate) async fn upsert(&mut self, peer: PeerConfig) -> Result<(), StoreError> {
        self.modify(move |contents| {
            contents.peers.retain(|p| p.address != peer.address);
            contents.peers.push(peer);
            true
        })
        .await
    }

    /// Takes out what is saved for a removed peer.
    pub(crate) async fn remove(
        &mut self,
        address: IpAddr,
        removal: Removal,
    ) -> Result<(), StoreError> {
        self.modify(move |contents| {
            let before = (contents.peers.len(), contents.policies.len());
            contents.peers.retain(|p| p.address != address);
            if removal == Removal::PeerAndPolicies {
                contents.policies.retain(|p| p.address != address);
            }
            (contents.peers.len(), contents.policies.len()) != before
        })
        .await
    }

    /// Saves a policy change, replacing one for the same peer and direction.
    pub(crate) async fn store_policy(&mut self, policy: StoredPolicy) -> Result<(), StoreError> {
        self.modify(move |contents| {
            contents.policies.retain(|p| p.key() != policy.key());
            contents.policies.push(policy);
            contents.policies.sort_by_key(StoredPolicy::key);
            true
        })
        .await
    }

    pub(crate) async fn clear_policy(
        &mut self,
        address: IpAddr,
        direction: Direction,
    ) -> Result<(), StoreError> {
        self.modify(move |contents| {
            let before = contents.policies.len();
            contents
                .policies
                .retain(|p| p.key() != (address, direction));
            contents.policies.len() != before
        })
        .await
    }

    /// Reads, applies `change` and, if it returns true, writes back. Runs on a
    /// blocking thread: the flushes can take milliseconds. Dropping the future
    /// does not stop that thread, so it keeps the write lock until it is done.
    async fn modify(
        &mut self,
        change: impl FnOnce(&mut Contents) -> bool + Send + 'static,
    ) -> Result<(), StoreError> {
        let store = self.store.clone();
        let held = Arc::clone(&self.held);
        tokio::task::spawn_blocking(move || {
            let _held = held;
            let mut contents = store.contents()?;
            if change(&mut contents) {
                store.replace_all(&contents)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Task(e.to_string()))?
    }
}

/// One change under its own writer, for tests.
#[cfg(test)]
impl DynamicPeerStore {
    pub(crate) async fn upsert(&self, peer: PeerConfig) -> Result<(), StoreError> {
        self.writer().await.upsert(peer).await
    }

    pub(crate) async fn remove(&self, address: IpAddr) -> Result<(), StoreError> {
        self.writer()
            .await
            .remove(address, Removal::PeerAndPolicies)
            .await
    }
}

/// Reports a change to `peer` that is in effect but was not saved.
///
/// For a change whose caller is not told: `RemovePeer` has answered by now,
/// and an `AddPeer` for an address the config file names succeeds without it.
/// An `AddPeer` that would have been durable is refused instead.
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
