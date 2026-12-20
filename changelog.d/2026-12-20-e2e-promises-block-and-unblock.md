## 2026-12-20 (ironbgp-e2e: a block and an unblock are checked at the receiving peer)

Two end-to-end tests now check what the peer receives, not only what ironbgpd holds.

- `{frr,bird}_{v4,v6}_exact_preservation_and_own_address` also originate a host route with an
  exact next hop and a community, as a controller sends a block, and check that FRR and BIRD store
  exactly that next hop and that community, and that routes originated without one arrive without
  one (RFC 1997: "All routes with this attribute belong to the communities listed in the
  attribute").
- `batch_withdraw_removes_specified_prefixes` unblocks a batch of IPv4 and IPv6 host routes and
  checks that GoBGP loses exactly those, and keeps the others (RFC 4271 §9.1.3, RFC 4760 §4). Routes
  originated afterwards arrive first, so a missing or extra withdrawal is not merely late.
