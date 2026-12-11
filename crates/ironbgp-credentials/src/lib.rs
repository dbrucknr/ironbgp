#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod md5;
#[cfg(feature = "serde")]
mod md5_serde;

pub use md5::{Md5Password, Md5PasswordError};
