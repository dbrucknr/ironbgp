## 2026-12-19 (ironbgpd: `ListCandidates` takes an IPv6 prefix)

`ListCandidates`, and so `ironbgp route candidates`, refused every IPv6 prefix with
`INVALID_ARGUMENT` ("not valid CIDR notation"): the handler parsed IPv4 only, while
`GetBestRoute` took both families. It now answers from the IPv6 Loc-RIB too. Nothing changes on
the wire: the request and the response already carried prefixes as text.

Tests, for both families: every peer's route is returned and not only the best, host bits name the
same destination (RFC 4271 §4.3, RFC 4760 §5), an absent prefix is an empty list, and a malformed
prefix is refused and named. Every other call in `grpc.rs` that takes a prefix, and the CLI
commands, already took both families.
