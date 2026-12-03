## 2026-12-02 (pathvectord: the whole configuration is validated before anything starts, and `pathvectord check` — issue #234)

A configuration got no comprehensive check before the daemon bound sockets and spawned
sessions. Two peers with one address started two sessions over shared per-peer state;
the file accepted values that `AddPeer` refused (AS 23456); settings that could not
work (a BGP Role on an iBGP peer, TCP MD5 toward an IPv6 peer that must be enforced) were
logged or noticed only when a session failed to come up.

`Config::validate()` now runs, with the filesystem checks, before any socket is bound,
task spawned, kernel route touched or file written, and, once the file has decoded,
returns every problem together. The sidecar's peers are merged in first, so the daemon is checked as it will
run, and an error on a saved peer names the sidecar. `AddPeer` runs the same per-peer
rules, so a peer cannot be added that the file would be refused for.

`pathvectord check <config>` runs exactly that, changes nothing (the sidecar's
permissions included), and exits 0 or 1. `pathvectord <config>` runs it as its first
step and prints the same message.

Refused (RFC clauses in `pathvectord/README.md`, "Checking a configuration"): AS 0
(RFC 7607) and AS_TRANS (RFC 6793) as any identity; BGP Identifier 0.0.0.0 (RFC 6286
§2.1); hold time 1 or 2 (RFC 4271 §4.2); `connect_retry_time = 0`; a repeated peer
address; an address no peer can have; peer `port = 0`; `role` on an iBGP peer
(RFC 9234 §4), `is_rr_client` on an eBGP peer (RFC 4456 §4), `confederation_member`
without or against the confederation (RFC 5065 §4); TCP MD5 toward an IPv6 peer under
`tcp_md5_enforcement = "required"` (RFC 5925 §8); two listeners on overlapping addresses
and one port (each at the address it binds: `metrics_address`, `health_address`, the
management address, and every address for BGP); a `fib_journal`, sidecar or management file that cannot be used.
Warnings, not errors: Last ASNs as `local_as` (RFC 7300 §5 says "SHOULD NOT" treat them
as errors), a Restart Time over 4095 (clamped as before), a listener port of 0, limits
that do nothing.

Syntax, type and credential-construction errors stop decoding at the first error: a file
that is not TOML, a value of the wrong type, or an `md5_password` that is empty or over 80
bytes (ADR-015: `Md5Password` stays a validated type that never holds an unchecked
secret; diagnostics never print the password). Once decoding succeeds, the remaining
errors are collected together; AS 0 and a zero BGP Identifier are no longer refused by
the parser but reported with everything else. The journal and sidecar checks follow how they are written (a new
file renamed over the old one): their directory must be writable and a leftover temporary
file usable, while the file itself need not be writable.

**Behaviour changes to know about.** A configuration that only logged a warning before
(role on an iBGP peer, `is_rr_client` on an eBGP peer, `confederation_member` with no
`confederation_id`) is now refused; `check` names each. The README no longer says a
loopback BGP Identifier is refused by the RFC: RFC 6286 §2.1 requires only non-zero.
A peer named in both the file and the sidecar is still one peer, the file's, now with a
warning at `check`; the saved entry and its stored policy restrictions are kept (ADR-015,
accepted; issue #234 asked for an error).

Proof: `src/validation/tests.rs` (each rule from its clause, accepted and refused
cases, and that errors found after decoding come together), `src/preflight.rs` (sidecar and file
together, nothing created, the sidecar's mode untouched), `grpc.rs`
(`add_peer_applies_the_same_rules_as_the_config_file`), and `tests/check_command.rs`,
which runs the real binary: `check`'s exit status and messages, a refused start
printing the same message, binding no port and writing no file, and a valid
configuration still starting.
