## 2026-11-30 (pathvectord: `OriginateRoute` honours `next_hop` for IPv6 prefixes — related to issue #280)

`OriginateRoute` and `OriginateRoutes` never read `next_hop` for an IPv6 prefix.
Any string was accepted, the route had no next hop so next-hop resolution was
skipped, and iBGP peers were sent `::`, which BIRD rejects as an invalid
NEXT_HOP.

**Behaviour changes for IPv6 origination:**

- `""` and `::` mean this speaker. iBGP and confederation peers, like eBGP peers,
  are now sent `local_ipv6` (RFC 4271 §5.1.3, applied to `MP_REACH_NLRI` by
  RFC 4760 §3). Without `local_ipv6` the route is sent to no peer instead of
  carrying `::`.
- Any other value is stored and sent to iBGP and confederation peers. It must
  resolve, or the route is not advertised (RFC 4271 §9.1.2). A caller that has
  been passing a placeholder should send `::`.
- A value that is not an IPv6 address, or is link-local, loopback, multicast or
  IPv4-mapped, fails with `INVALID_ARGUMENT` (RFC 4271 §6.3, RFC 2545 §3). One
  such entry rejects the whole batch.
- `ListOriginatedRoutes` returns the next hop of an IPv6 route that was given
  one, and none for `""` or `::`. A reconciling controller should compare it as
  it does for IPv4.

Originated IPv6 routes are still not installed in the kernel: a locally
originated route is now excluded from IPv6 FIB programming explicitly, since
having a next hop would otherwise have started installing it. When an originated
route becomes best, the kernel route the daemon installed for a learned one is
now removed (RFC 4271 §9.1.2), so the host no longer forwards through the
displaced peer. This applies to IPv6 only.

eBGP peers are still sent `local_ipv6` whatever next hop was requested (#280).

Proved by `daemon/originate_next_hop_v6_tests.rs` (both RPCs, each peer type,
resolution, withdrawal, late-establishing sessions, kernel FIB),
`originated_next_hop.rs` and `prepare_outbound_v6` unit tests.
