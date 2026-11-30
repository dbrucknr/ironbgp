//! What pathvectord keeps across a restart, and how. The operator's view is in
//! `pathvectord/PERSISTENCE.md`.
//!
//! The static config file is the source of truth at startup. The one runtime
//! change that is saved is the set of dynamic peers (`AddPeer`, `RemovePeer`),
//! in the dynamic-peer sidecar next to the config file. Everything else is
//! lost when the process ends.
//!
//! | Module | Layer |
//! |---|---|
//! | `class`, `instance` | domain: what survives a restart, and telling processes apart |
//! | `format` | domain: the sidecar's text format (no I/O) |
//! | `store` | adapter: the sidecar file |
//! | `cli` | adapter: `pathvectord sidecar ...` |

mod class;
pub(crate) mod cli;
mod format;
mod instance;
mod store;

pub(crate) use class::{PeerPersistence, Persistence, merge_dynamic_peers};
pub(crate) use instance::DaemonInstanceId;
pub(crate) use store::{DynamicPeerStore, report_unsaved_change};
