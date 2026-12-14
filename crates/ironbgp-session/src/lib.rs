#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

pub mod framing;
pub mod fsm;
#[cfg(feature = "lab-mutants")]
pub mod lab_mutant;
pub mod message;
mod mutants;
pub mod transport;
