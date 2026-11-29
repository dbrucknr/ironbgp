#![doc = include_str!("../README.md")]

mod md5;
#[cfg(feature = "serde")]
mod md5_serde;

pub use md5::{Md5Password, Md5PasswordError};
