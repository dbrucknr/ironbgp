//! Coordinated shutdown, independent of what is being shut down.
//!
//! | Part | Module |
//! |---|---|
//! | Policy as data: deadline, mode, reason, session commands (no I/O) | [`policy`] |
//! | Requests to stop: SIGINT, SIGTERM | [`signals`] |
//! | The sequence, over ports the daemon implements | [`coordinator`] |
//!
//! The daemon's side of the ports is `daemon/shutdown.rs`. The policy is
//! documented for operators in `crates/pathvectord/README.md`.

pub mod coordinator;
pub mod policy;
pub mod signals;

pub use policy::{ShutdownDeadline, ShutdownMessage, ShutdownMode};
pub use signals::{Signal, StopRequests};
