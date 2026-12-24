# RFC Requirements — ironbgp-sys

This crate owns the **kernel integration layer**: Linux routing table (FIB) access via
rtnetlink and TCP socket options. It is Linux-specific; non-Linux platforms compile against
no-op stubs so the rest of the workspace builds on macOS for development.

**Status key:** ✅ Implemented and tested | ⚠️ Partial — see notes | ❌ Not started  
**Verified by key:** `test_name` — unit test | `proptest` — property test | `—` — no automated verification

---

## RFC 4271 §5.1.3 — This Host as the Next Hop

**Owns:** Which addresses are the host's own, read from the kernel, and refusing to
resolve a next hop to one of them.  
**Boundary:** `ironbgpd` decides what is installed, and that a received route with such a
NEXT_HOP is not selected (§6.3 (a)).  
**Amendments checked:** RFC 7606 §7.3 covers a NEXT_HOP of the wrong length only; RFC 4760
§3 applies the NEXT_HOP rules to `MP_REACH_NLRI`.

| Requirement | File | Status | Verified by |
|---|---|---|---|
| "A BGP speaker SHALL NOT install a route with itself as the next hop": neither NEXT_HOP nor the immediate gateway is an address of this host, in both families | `src/fib/mod.rs` (`next_hop_v4`, `next_hop_v6`) | ✅ | `this_host_is_never_a_next_hop_to_install` |
| The addresses are the kernel's, as they come and go, by notification, dump and resync | `src/fib/linux.rs`, `src/fib/route.rs`, `src/fib/own.rs` | ✅ | `the_hosts_addresses_are_followed_in_both_families`, `an_address_on_two_interfaces_is_own_until_both_are_removed`, the mirror and supervisor property tests, `an_address_assigned_to_the_host_is_not_a_next_hop_until_removed` (live, CI) |
| Not recognised: IPv6 link-local addresses and `::1` (RFC 4291 §2.5.3, §2.5.6: not unique to one host); addresses in a VRF whose table is not tracked | `src/fib/own.rs` | ⚠️ | `link_local_and_loopback_ipv6_addresses_do_not_identify_this_host`, `other_routes_of_the_local_table_and_other_vrfs_are_not_own_addresses` |

---

## RFC 4271 §9.1.2.1 — Resolvability Follows the Interface

**Owns:** Keeping the snapshot next hops are resolved against as the kernel's table is.  
**Boundary:** `ironbgp-rib` excludes routes whose NEXT_HOP does not resolve.  

| Requirement | File | Status | Verified by |
|---|---|---|---|
| "Routes referencing interfaces [...] are considered resolvable if the state of the referenced interface is up and if IP processing is enabled on this interface": the IPv4 routes the kernel drops without a notification when a link goes down, or loses its last address, or a nexthop object is deleted, leave the snapshot (#184) | `src/fib/flush.rs`, `src/fib/supervisor.rs` | ✅ | `kernel_fib_flush_netns` (live, CI), `flushed_routes_leave_with_the_dump_that_follows`, `a_flush_after_a_dump_listed_the_route_forces_a_redump`, `any_history_of_changes_and_faults_converges_to_the_kernel_table` |
| The same for a link that is set up but has no carrier: the kernel keeps its routes, marked `linkdown`, and the snapshot does not read the mark | `src/fib/linux.rs` | ⚠️ | — |

---

## RFC 7999 — BLACKHOLE Community (Kernel Programming)

**Owns:** The kernel half of BLACKHOLE route handling: install and remove
`RTN_BLACKHOLE` routes via rtnetlink. The `FibWrite` trait exposes
`install_blackhole_v4/v6` and `withdraw_blackhole_v4/v6`; `FibWriter` (Linux) and
the stub (non-Linux) implement both.  
**Boundary:** Detection of the BLACKHOLE community and the decision to program a null
route lives in `ironbgpd`. The `is_blackhole()` predicate lives in `ironbgp-types`.  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc7999

| Requirement | File | Status | Verified by |
|---|---|---|---|
| `RTN_BLACKHOLE` route type used (not `RTN_UNICAST`) | `src/fib/linux.rs` | ✅ | `a_null_route_request_is_a_blackhole_without_a_next_hop` (IPv4 and IPv6) |
| No gateway attribute in blackhole route message | `src/fib/linux.rs` | ✅ | `a_null_route_request_is_a_blackhole_without_a_next_hop` |
| Blackhole route tagged `RTPROT_BGP` so withdrawal can match it | `src/fib/linux.rs` | ✅ | `a_null_route_request_is_a_blackhole_without_a_next_hop` |
| Withdrawal uses same `RTM_DELROUTE` path as unicast routes | `src/fib/linux.rs` | ✅ | `a_delete_request_names_exactly_what_the_add_named` (a null route among the cases) |
| Non-Linux stub returns `Ok(())` for all blackhole methods | `src/fib/stub.rs` | ✅ | `fib_write_trait_install_blackhole_v4_is_noop`, `fib_write_trait_withdraw_blackhole_v4_is_noop`, `fib_write_trait_install_blackhole_v6_is_noop`, `fib_write_trait_withdraw_blackhole_v6_is_noop` |

---

## RFC 2385 — Protection of BGP Sessions via TCP MD5 Signatures

**Owns:** The `TCP_MD5SIG` socket option (`setsockopt`) for authenticating BGP
sessions: `install_tcp_md5_key(fd, peer_ip, &TcpMd5Key)` and
`remove_tcp_md5_key(fd, peer_ip)`, and an exact report of whether the key is enforced.  
**Boundary:** When to install a key, and what to do when it cannot be enforced, is the
caller's policy (`ironbgp-session::transport::tcp_md5`, configured by `ironbgpd`).  
**Datatracker:** https://datatracker.ietf.org/doc/html/rfc2385

| Requirement | File | Status | Verified by |
|---|---|---|---|
| Keys of 1–80 bytes accepted, any bytes (RFC 2385 §2.0 "nature of the key is deliberately left unspecified"; §4.5 at least 80 printable ASCII bytes) | `src/tcp/key.rs` | ✅ | `keys_of_1_and_80_bytes_are_accepted`, `prop_any_1_to_80_bytes_is_a_key` |
| Key over 80 bytes rejected (`TCP_MD5SIG_MAXKEYLEN`) | `src/tcp/key.rs` | ✅ | `key_longer_than_80_bytes_is_rejected`, `prop_over_80_bytes_is_rejected` |
| Empty key rejected: Linux reads zero `tcpm_keylen` as delete (issue #58) | `src/tcp/key.rs` | ✅ | `empty_key_is_rejected` |
| Key deletion is a separate operation; really stops enforcement; `ENOENT` when absent | `src/tcp/mod.rs` | ✅ | `removing_the_key_stops_enforcement` (live) |
| Unenforceable key never reported as success: `ENOPROTOOPT`/`EOPNOTSUPP`, non-Linux → `Unsupported` (RFC 5925 §8; issue #58) | `src/tcp/mod.rs` | ✅ | `enoprotoopt_and_eopnotsupp_mean_unsupported`, `non_linux_reports_platform_unsupported`, `unsupported_kernel_is_never_reported_as_enforced` (live) |
| Matching keys connect and exchange data | `src/tcp/linux.rs` | ✅ | `matching_keys_connect_and_exchange_data` (live, CI) |
| Unsigned, wrongly signed and unexpectedly signed SYNs dropped without reply (RFC 2385 §2.0, §4.1) | kernel | ✅ | `unsigned_client_cannot_reach_keyed_listener`, `wrong_key_cannot_connect`, `signed_client_cannot_reach_unkeyed_listener` (live, CI) |
| Re-installing replaces the key (rotation) | kernel | ✅ | `reinstalling_replaces_the_key` (live, CI) |
| The `setsockopt` argument is the UAPI `struct tcp_md5sig`: `__u16 tcpm_keylen` in native byte order at offset 130, 216 bytes (issue #60) | `src/tcp/linux.rs` | ✅ | compile-time offset checks, `the_key_length_is_a_native_endian_u16_at_offset_130`, `prop_every_byte_is_where_the_header_puts_it`, `keys_of_1_and_80_bytes_are_enforced_at_their_length` (live, CI) |
| Key redacted from `Debug` | `src/tcp/key.rs` | ✅ | `debug_output_redacts_the_key` |
| IPv6 peers: `struct sockaddr_in6` in `tcpm_addr`, enforced like IPv4 (issue #188) | `src/tcp/linux.rs` | ✅ | the live tests above, each in `ipv4` and `ipv6`; `prop_every_byte_is_where_the_header_puts_it` |
| A key for a link-local address covers it on every link (Linux reads no scope from the key's address) | kernel | ✅ | `a_key_for_a_link_local_peer_covers_every_link` (live, network namespace, CI) |
| A key for an IPv4-mapped address is enforced on the socket's IPv4 segments | kernel | ✅ | `a_key_for_an_ipv4_mapped_peer_is_enforced` (live, CI) |
| A peer of another family than the socket is an error, not "unsupported" | `src/tcp/mod.rs` | ✅ | `a_peer_of_the_other_family_is_an_error` |

"(live)" tests are in `tests/tcp_md5_loopback.rs`, except the link-local one, in
`tests/tcp_md5_link_local_netns.rs`; "(live, CI)" ones need a kernel with
`CONFIG_TCP_MD5SIG` and fail rather than skip when `CI` is set.
