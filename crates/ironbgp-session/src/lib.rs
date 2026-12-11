#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

pub mod framing;
pub mod fsm;
pub mod message;
mod mutants;
pub mod transport;
