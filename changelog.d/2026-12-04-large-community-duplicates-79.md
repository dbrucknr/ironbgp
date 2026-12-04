## 2026-12-04 (pathvector-types/policy/rib/session: no duplicate large communities — issue #79)

RFC 8092 §3: "Duplicate BGP Large Community values MUST NOT be transmitted. A
receiving speaker MUST silently remove redundant BGP Large Community values
from a BGP Large Community attribute." Neither half was met: duplicates from a
peer, from `OriginateRoute` or from a repeated `AddLargeCommunity` action were
stored and advertised.

A new `pathvector_types::LargeCommunities` set, which keeps each value's first
position, is now the type of `PathAttribute::LargeCommunities` and of
`RareAttrs::large_communities`. The decoder therefore removes repeats from a
received attribute, a stored route holds none, and the encoder cannot be given
one. `AddLargeCommunity` leaves a route that already has the value untouched,
which also keeps attributes shared between routes. Route listings return the
set, so a controller that compares requested with listed large communities must
drop repeats from its own list first.

**Breaking for library users:** build the attribute or field from a `Vec` with
`.into()`. It reads as a slice.

Standard and extended communities are unchanged.

Tests: `pathvector-session/tests/large_community_duplicates.rs` (hand-built
wire bytes in, hand-walked wire bytes out), IPv4 and IPv6 export and
origination tests in `pathvectord`, and a property test of the set against a
first-occurrence model.
