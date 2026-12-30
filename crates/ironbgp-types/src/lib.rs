#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod afi;
mod asn;
mod aspath;
mod attr;
mod community;
mod nlri;
mod partial;
mod peer_type;
mod role;

pub use afi::{Afi, AfiSafi, Safi};
pub use asn::{Asn, ReservedAsZero, SpeakerAsn};
pub use aspath::{As4Path, AsPath, AsPathSegment};
pub use attr::{Aggregator, AtomicAggregate, LocalPref, Med, NextHop, Origin, UnknownAttribute};
pub use community::{Community, ExtendedCommunity, LargeCommunities, LargeCommunity};
pub use nlri::{InvalidPrefixLen, Nlri, ParsePrefixError};
pub use partial::PartialBits;
pub use peer_type::PeerType;
pub use role::Role;

pub use ipnetx::interfaces::IpAddress;
pub use ipnetx::prefix::IpPrefix;

#[cfg(test)]
mod prop_tests;

#[cfg(kani)]
mod kani_proofs;
