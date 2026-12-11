#![no_main]
#![forbid(unsafe_code)]

// A prefix in CIDR text from an untrusted management client: every prefix
// field of the gRPC API (OriginateRoute, WithdrawRoute, GetBestRoute, ...) is
// parsed as `Nlri<A>`, through `ironbgp_types`'s `FromStr`.
//
// What a prefix is comes from the standard library's address syntax, not from
// the parser under test: `address/length`, the address as `Ipv4Addr` or
// `Ipv6Addr` reads it and the length a decimal number no larger than the
// family's width (32 or 128). So:
//
// - anything accepted has that form, and the prefix holds exactly that
//   address and that length. The parser keeps host bits (ironbgp_types
//   documents `Nlri::new` and ipnetx's `FromStr` as preserving them; the RIB
//   masks); so its network address, `masked()`, must be the address with
//   every bit past the length cleared, computed here on the integer;
// - that form, with a length of plain digits, is accepted;
// - what is accepted prints as text that is accepted again, as the same
//   prefix (the API returns prefixes in this text).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use ironbgp_types::{IpAddress, Nlri};
use libfuzzer_sys::fuzz_target;

fn check<A>(s: &str, width: u8, bits: fn(A) -> u128)
where
    A: IpAddress + FromStr + std::fmt::Debug + PartialEq + Copy,
    Nlri<A>: FromStr + std::fmt::Display + std::fmt::Debug + PartialEq,
{
    let parsed = s.parse::<Nlri<A>>();
    let form = s.rsplit_once('/').and_then(|(addr, len)| {
        let addr = addr.parse::<A>().ok()?;
        let digits = !len.is_empty() && len.bytes().all(|b| b.is_ascii_digit());
        let len = len.parse::<u8>().ok().filter(|&l| l <= width)?;
        Some((addr, len, digits))
    });
    match (&parsed, form) {
        (Ok(n), Some((addr, len, _))) => {
            assert_eq!(n.prefix_len(), len, "length of {s:?}");
            assert!(n.prefix().ip() == addr, "address of {s:?}: {n:?}");
            // The family's `width` low bits, of which the top `len` are kept.
            let field = u128::MAX >> (128 - u32::from(width));
            let host = u128::MAX
                .checked_shr(128 - u32::from(width) + u32::from(len))
                .unwrap_or(0);
            let keep = field & !host;
            assert_eq!(
                bits(n.masked().prefix().ip()),
                bits(addr) & keep,
                "network address of {s:?}: {n:?}"
            );
            assert_eq!(n.masked().prefix_len(), len, "masked length of {s:?}");
            let text = n.to_string();
            let again = text.parse::<Nlri<A>>();
            assert!(
                matches!(&again, Ok(m) if m == n),
                "{s:?} printed as {text:?}, which reads as {:?}",
                again.as_ref().ok()
            );
        }
        (Ok(n), None) => panic!("{s:?} is not a prefix, yet it read as {n:?}"),
        (Err(_), Some((_, _, true))) => panic!("{s:?} is a prefix, yet it was refused"),
        (Err(_), _) => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    check::<Ipv4Addr>(s, 32, |a| u128::from(u32::from(a)));
    check::<Ipv6Addr>(s, 128, u128::from);
});
