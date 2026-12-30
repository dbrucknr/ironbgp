#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

pub mod adj_rib_in;
pub mod adj_rib_out;
pub mod best_path;
mod best_table;
mod canonical;
pub mod growing;
mod intern;
pub mod invariants;
pub mod loc_rib;
#[cfg(any(test, feature = "model"))]
#[doc(hidden)]
pub mod model;
mod mutants;
pub mod next_hop;
pub mod oracle;
pub mod outbound;

mod peer;
mod peer_slots;
mod prefix_table;
mod records;
mod resolution_watch;
mod route;
mod route_ref;
pub mod unsent;

#[cfg(test)]
mod prop_tests;
#[cfg(test)]
mod record_tests;
#[cfg(test)]
mod reresolve_tests;
#[cfg(test)]
mod size_model_tests;

pub use adj_rib_in::AdjRibIn;
pub use adj_rib_out::{
    AdjRibOut, DEFERRED_SEEN_MOST, InsertOutcome, Owed, Owes, StaleDeferred, StaleWithdrawal,
};
pub use intern::{RareAttrsInterner, SETTLE_RETRY_MAX, SETTLE_TICKS};
pub use loc_rib::{BestPathChange, LocRib, RibView};
pub use peer::PeerId;
pub use records::{AttrRecord, RecordSet, RecordTable, live_records};
pub use route::{EffectiveRouterId, RareAttrs, Route, RouteAttrs, RouteBuilder, Staleness};
pub use route_ref::{RouteRef, SharedRoute};
pub use unsent::UnsentIndex;
