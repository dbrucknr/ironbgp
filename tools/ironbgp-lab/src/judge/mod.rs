//! The route-by-route judge (#287): what the router must hold, from the
//! driver's own ledger, against what it does hold, from its table and from
//! the session on the wire. See `lab/frr-judge/README.md`.
//!
//! BGP attribute and timer names (AS_PATH, NEXT_HOP, ...) are written as the
//! RFCs write them, not as code.
#![allow(clippy::doc_markdown)]

pub mod bmp;
pub mod checks;
pub mod corrected;
pub mod coverage;
pub mod driver;
pub mod junos;
pub mod limit;
pub mod model;
pub mod outage;
pub mod recovery;
pub mod rib;
pub mod router;
pub mod run;
pub mod scenarios;
pub mod wire;
