//! containerlab harness that judges `ironbgpd` from outside: by what a
//! receiving router holds and by whether packets arrive (#276, #277).
//!
//! See `lab/README.md` for the topology, how to run it and what each
//! assertion means.

#![forbid(unsafe_code)]

pub mod catalogue;
pub mod ceos;
pub mod evidence;
pub mod exec;
pub mod exporter;
pub mod frr;
pub mod judge;
pub mod kernel;
pub mod lab;
pub mod live;
pub mod probe;
pub mod record;
pub mod router;
pub mod scenario;
pub mod soak;
pub mod summary;
pub mod verdict;
