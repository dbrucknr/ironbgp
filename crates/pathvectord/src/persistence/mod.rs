//! What pathvectord keeps across a restart, and how. The operator's view is in
//! `crates/pathvectord/PERSISTENCE.md`.
//!
//! The static config file is the source of truth at startup, except for what a
//! sidecar next to it records: dynamic peers (`AddPeer`, `RemovePeer`) and
//! policy changes (`SetImportDefault`, `SetExportDefault`). Everything else is
//! lost when the process ends.
//!
//! | Module | Layer |
//! |---|---|
//! | `class`, `instance` | domain: what survives a restart, and telling processes apart |
//! | `policy` | domain: stored policy changes and how they combine with definitions |
//! | `format` | domain: the sidecar's text format (no I/O) |
//! | `store` | adapter: the sidecar file |
//! | `cli` | adapter: `pathvectord sidecar ...` |

mod class;
pub(crate) mod cli;
mod format;
#[cfg(test)]
pub(crate) mod held_disk;
mod instance;
mod policy;
mod store;

pub(crate) use class::{
    PeerPersistence, Persistence, RestoreReport, Restored, apply_stored, restore,
};
#[cfg(test)]
pub(crate) use format::Contents;
pub(crate) use instance::DaemonInstanceId;
pub(crate) use policy::{Action, Direction, PerFamily, PolicyDefaults, PolicyLedger, StoredPolicy};
pub(crate) use store::{DynamicPeerStore, Removal, StoreError, Writer, report_unsaved_change};
