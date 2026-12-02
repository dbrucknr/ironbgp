//! Churn and soak harness for `pathvectord` (`PRODUCTION_READINESS.md` PR-6,
//! issue #236).
//!
//! A seeded, synthetic multi-peer workload against a real daemon, judged by
//! what the peers receive on the wire. Needs no MRT file.

pub mod checks;
pub mod controller;
pub mod converge;
pub mod evidence;
pub mod fixture;
pub mod hooks;
pub mod link;
pub mod params;
pub mod procstat;
pub mod rng;
pub mod rtr;
pub mod runner;
pub mod speaker;
pub mod startup;
pub mod table;
pub mod topology;
pub mod wire;
pub mod workload;
