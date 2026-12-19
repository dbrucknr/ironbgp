//! The origination soak (#286): one ironbgpd, one eBGP router, and a
//! stand-in controller that loads, changes, bursts and rests in repeating
//! cycles. See `lab/soak/README.md`.
//!
//! A run writes records ([`records`]) and nothing but those records is
//! judged ([`judge`]), by the limits written before it started ([`plan`]).
//! Missing records fail. `ironbgp-lab soak-judge --dir` judges a recorded
//! run again.
//!
//! It lives beside the route-by-route judge (`crate::judge`) because it
//! shares what makes that one independent of ironbgpd: the route a peer must
//! receive (`judge::model::peer_route`), the router's adapters, the probe
//! judgement (`crate::live`) and the fail-closed verdict (`crate::verdict`).
#![allow(clippy::doc_markdown, clippy::many_single_char_names)]

pub mod fault;
pub mod growth;
pub mod judge;
#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::format_collect,
    clippy::format_push_string
)]
mod judge_tests;
pub mod latency;
pub mod logs;
pub mod model;
pub mod monitor;
pub mod mrt;
pub mod performed;
pub mod plan;
pub mod records;
pub mod router;
pub mod run;
pub mod wire;
pub mod workload;
