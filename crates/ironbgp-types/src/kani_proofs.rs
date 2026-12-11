//! Kani proofs of prefix length validation, masking and containment.
//!
//! Each proof covers every input of its type, not a sample: every 32-bit or
//! 128-bit address, every length byte and every address tested against the
//! prefix. The expected values are written here from the definitions, with
//! plain integer masks, and never call into `ipnetx`, which implements the
//! prefix arithmetic `Nlri` wraps:
//!
//! - RFC 4271 §4.3: the Length "indicates the length in bits of the IP address
//!   prefix", and "the value of the trailing bits is irrelevant". A length
//!   above the address width names no prefix; a prefix is its first `len`
//!   bits.
//! - A prefix contains an address when the two agree on those first `len`
//!   bits. Two prefixes share an address exactly when they agree on the bits
//!   of the shorter one (CIDR prefixes nest or are disjoint).
//!
//! Run with `just kani` (`cargo kani -p ironbgp-types`). The proptest
//! properties in `prop_tests.rs` sample the same space; these close it.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::Nlri;

/// The netmask of a `len`-bit IPv4 prefix, `len <= 32`.
fn mask_v4(len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(len))
    }
}

/// The netmask of a `len`-bit IPv6 prefix, `len <= 128`.
fn mask_v6(len: u8) -> u128 {
    if len == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(len))
    }
}

/// IPv4: a length is accepted exactly when it is at most 32; the prefix keeps
/// the address and length it was given; `masked` clears exactly the bits past
/// the length and is idempotent; `contains` agrees with the mask on every
/// address; default and host routes are lengths 0 and 32.
#[kani::proof]
fn nlri_v4_length_masking_and_containment() {
    let ip: u32 = kani::any();
    let len: u8 = kani::any();
    let result = Nlri::new(Ipv4Addr::from(ip), len);
    assert_eq!(result.is_ok(), len <= 32);
    let Ok(nlri) = result else { return };

    let mask = mask_v4(len);
    assert_eq!(nlri.prefix_len(), len);
    assert_eq!(u32::from(nlri.prefix().ip()), ip);

    let network = nlri.masked();
    assert_eq!(network.prefix_len(), len);
    assert_eq!(u32::from(network.prefix().ip()), ip & mask);
    assert_eq!(network.masked(), network);

    let addr: u32 = kani::any();
    let inside = (addr ^ ip) & mask == 0;
    assert_eq!(nlri.contains(Ipv4Addr::from(addr)), inside);
    assert_eq!(network.contains(Ipv4Addr::from(addr)), inside);

    assert_eq!(nlri.is_default_route(), len == 0);
    assert_eq!(nlri.is_host_route(), len == 32);

    // Not vacuous: both verdicts, with host bits present, are reachable.
    kani::cover!(inside && ip & !mask != 0, "inside, host bits set");
    kani::cover!(!inside && len > 0 && len < 32, "outside");
}

/// IPv6: the same as [`nlri_v4_length_masking_and_containment`], with 128.
#[kani::proof]
fn nlri_v6_length_masking_and_containment() {
    let ip: u128 = kani::any();
    let len: u8 = kani::any();
    let result = Nlri::new(Ipv6Addr::from(ip), len);
    assert_eq!(result.is_ok(), len <= 128);
    let Ok(nlri) = result else { return };

    let mask = mask_v6(len);
    assert_eq!(nlri.prefix_len(), len);
    assert_eq!(u128::from(nlri.prefix().ip()), ip);

    let network = nlri.masked();
    assert_eq!(network.prefix_len(), len);
    assert_eq!(u128::from(network.prefix().ip()), ip & mask);
    assert_eq!(network.masked(), network);

    let addr: u128 = kani::any();
    let inside = (addr ^ ip) & mask == 0;
    assert_eq!(nlri.contains(Ipv6Addr::from(addr)), inside);
    assert_eq!(network.contains(Ipv6Addr::from(addr)), inside);

    assert_eq!(nlri.is_default_route(), len == 0);
    assert_eq!(nlri.is_host_route(), len == 128);

    kani::cover!(inside && ip & !mask != 0, "inside, host bits set");
    kani::cover!(
        !inside && len > 64 && len < 128,
        "outside, past the first 64 bits"
    );
}

/// IPv4: two prefixes overlap exactly when they agree on the bits of the
/// shorter one, whatever host bits either carries, and overlap is symmetric.
#[kani::proof]
fn nlri_v4_overlap() {
    let (a_ip, a_len): (u32, u8) = (kani::any(), kani::any());
    let (b_ip, b_len): (u32, u8) = (kani::any(), kani::any());
    kani::assume(a_len <= 32 && b_len <= 32);
    let a = Nlri::new(Ipv4Addr::from(a_ip), a_len).unwrap();
    let b = Nlri::new(Ipv4Addr::from(b_ip), b_len).unwrap();

    let shared = mask_v4(a_len.min(b_len));
    let expected = (a_ip ^ b_ip) & shared == 0;
    assert_eq!(a.overlaps(&b), expected);
    assert_eq!(b.overlaps(&a), expected);

    kani::cover!(expected && a_len != b_len, "nested");
    kani::cover!(!expected, "disjoint");
}
