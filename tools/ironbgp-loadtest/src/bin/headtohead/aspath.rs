//! The simulated peer's AS, prepended to each replayed route's `AS_PATH`.
//!
//! A collector's dump records each route as its collector peer sent it, so
//! the path's leftmost AS is that peer's, not the simulated peer's. A real
//! eBGP neighbour prepends its own AS (RFC 4271 §5.1.2 b), and a receiver
//! MAY check that it did (§6.3; RFC 7606 §7.2 makes the reaction
//! treat-as-withdraw). Holo always checks, so every peer's paths start with
//! its own AS, for every daemon.
//!
//! The attributes are `TABLE_DUMP_V2`'s, whose `AS_PATH` holds 4-octet AS
//! numbers (RFC 6396 §4.3.4), as the sessions do (they negotiate RFC 6793's
//! capability).

const AS_PATH: u8 = 2;
const AS_SEQUENCE: u8 = 2;
const EXTENDED_LENGTH: u8 = 0x10;

/// `attrs` with `asn` prepended to the `AS_PATH`, as RFC 4271 §5.1.2 b says:
/// into a leading `AS_SEQUENCE` that has room, else as a new `AS_SEQUENCE`
/// segment (a leading `AS_SET`, a full sequence, an empty path). A route
/// without an `AS_PATH` gets one. `None` if the attributes are truncated.
pub fn prepend_as(attrs: &[u8], asn: u32) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(attrs.len() + 8);
    let mut found = false;
    let mut rest = attrs;
    while !rest.is_empty() {
        let (&flags, after) = rest.split_first()?;
        let (&kind, after) = after.split_first()?;
        let (len, after) = if flags & EXTENDED_LENGTH != 0 {
            let (l, a) = after.split_at_checked(2)?;
            (usize::from(u16::from_be_bytes([l[0], l[1]])), a)
        } else {
            let (&l, a) = after.split_first()?;
            (usize::from(l), a)
        };
        let (value, after) = after.split_at_checked(len)?;
        rest = after;
        if kind == AS_PATH && !found {
            found = true;
            put(&mut out, flags, kind, &prepended(value, asn)?);
        } else {
            put(&mut out, flags, kind, value);
        }
    }
    if !found {
        put(&mut out, 0x40, AS_PATH, &prepended(&[], asn)?);
    }
    Some(out)
}

fn prepended(path: &[u8], asn: u32) -> Option<Vec<u8>> {
    let mut v = Vec::with_capacity(path.len() + 6);
    match path {
        [AS_SEQUENCE, n, tail @ ..] if *n < u8::MAX => {
            if tail.len() < usize::from(*n) * 4 {
                return None;
            }
            v.extend([AS_SEQUENCE, n + 1]);
            v.extend(asn.to_be_bytes());
            v.extend(tail);
        }
        _ => {
            v.extend([AS_SEQUENCE, 1]);
            v.extend(asn.to_be_bytes());
            v.extend(path);
        }
    }
    Some(v)
}

/// One attribute, switching to a two-octet length when it no longer fits
/// one.
fn put(out: &mut Vec<u8>, flags: u8, kind: u8, value: &[u8]) {
    if let Ok(len) = u8::try_from(value.len())
        && flags & EXTENDED_LENGTH == 0
    {
        out.extend([flags, kind, len]);
    } else {
        let len = u16::try_from(value.len()).unwrap_or(u16::MAX);
        out.extend([flags | EXTENDED_LENGTH, kind]);
        out.extend(len.to_be_bytes());
    }
    out.extend(value);
}

/// The leftmost AS of the `AS_PATH` in `attrs`, if it starts with an
/// `AS_SEQUENCE`: what a receiver's first-AS check compares with the peer's
/// AS. Read independently of [`prepend_as`], for the tests and the run's
/// own check.
pub fn first_as(attrs: &[u8]) -> Option<u32> {
    let mut rest = attrs;
    while rest.len() >= 3 {
        let (flags, kind) = (rest[0], rest[1]);
        let (len, hdr) = if flags & EXTENDED_LENGTH != 0 {
            (usize::from(u16::from_be_bytes([rest[2], *rest.get(3)?])), 4)
        } else {
            (usize::from(rest[2]), 3)
        };
        let value = rest.get(hdr..hdr + len)?;
        if kind == AS_PATH {
            return match value {
                [AS_SEQUENCE, count, asn @ ..] if *count > 0 => {
                    Some(u32::from_be_bytes(asn.get(..4)?.try_into().ok()?))
                }
                _ => None,
            };
        }
        rest = &rest[hdr + len..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN_IGP: [u8; 4] = [0x40, 1, 1, 0];
    const NEXT_HOP: [u8; 7] = [0x40, 3, 4, 192, 0, 2, 1];

    fn path(segments: &[(u8, &[u32])]) -> Vec<u8> {
        let mut v = Vec::new();
        for (t, asns) in segments {
            v.extend([*t, u8::try_from(asns.len()).unwrap()]);
            for a in *asns {
                v.extend(a.to_be_bytes());
            }
        }
        v
    }

    fn attrs(path_value: &[u8]) -> Vec<u8> {
        let mut v = ORIGIN_IGP.to_vec();
        put(&mut v, 0x40, AS_PATH, path_value);
        v.extend(NEXT_HOP);
        v
    }

    /// RFC 4271 §5.1.2 b 1: into the leading `AS_SEQUENCE`, leftmost;
    /// the other attributes untouched.
    #[test]
    fn the_peer_as_goes_leftmost_in_the_leading_sequence() {
        let before = attrs(&path(&[(2, &[64_496, 64_497])]));
        let after = prepend_as(&before, 65_101).unwrap();
        assert_eq!(after, attrs(&path(&[(2, &[65_101, 64_496, 64_497])])));
        assert_eq!(first_as(&before), Some(64_496));
        assert_eq!(first_as(&after), Some(65_101));
    }

    /// §5.1.2 b 2 and 3, and the overflow rule of b 1: a new sequence.
    #[test]
    fn a_set_an_empty_path_or_a_full_sequence_gets_a_new_segment() {
        let set = path(&[(1, &[64_496, 64_497])]);
        assert_eq!(
            prepend_as(&attrs(&set), 65_101).unwrap(),
            attrs(&[path(&[(2, &[65_101])]), set].concat())
        );
        assert_eq!(
            prepend_as(&attrs(&[]), 65_101).unwrap(),
            attrs(&path(&[(2, &[65_101])]))
        );
        let full: Vec<u32> = (0..255).map(|i| 64_512 + i).collect();
        let full = path(&[(2, &full)]);
        let after = prepend_as(&attrs(&full), 65_101).unwrap();
        // 1022 octets no longer fit a one-octet length.
        assert_eq!(after, attrs(&[path(&[(2, &[65_101])]), full].concat()));
        assert_eq!(first_as(&after), Some(65_101));
    }

    #[test]
    fn a_route_without_an_as_path_gets_one_and_truncation_is_refused() {
        let mut no_path = ORIGIN_IGP.to_vec();
        no_path.extend(NEXT_HOP);
        let after = prepend_as(&no_path, 65_101).unwrap();
        assert_eq!(first_as(&after), Some(65_101));
        let whole = attrs(&path(&[(2, &[64_496])]));
        assert_eq!(prepend_as(&whole[..whole.len() - 1], 65_101), None);
        // A sequence that claims more AS numbers than it carries.
        assert_eq!(prepend_as(&attrs(&[2, 3, 0, 0, 0xfb, 0xf0]), 65_101), None);
    }
}
