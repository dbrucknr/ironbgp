## 2026-12-24 (ironbgpd: say that a link-local IPv6 peer cannot be dialled — issue #760)

A peer at an IPv6 link-local address (`fe80::/10`, RFC 4291 §2.4) was accepted
without a word, but ironbgpd can never dial it: such an address is valid on one
link (RFC 4007 §6), and no setting names the interface. `ironbgpd check` and the
start now warn about one, in the config file or saved by `AddPeer`, and
`AddPeer` logs the same warning. It is not refused, because a session the peer
opens works: against BIRD 3.4.1 it established, exchanged IPv6 routes both ways
and came back after a restart of the peer. IPv4 link-local peers can be dialled
and are left alone.
