## 2026-12-24 (ironbgpd, ironbgp-client, ironbgp: `AddPeer` takes the config file's peer settings — issue #170, ADR-117)

A peer added over the management API could not be given a hold time, reconnect timers, a stale
timer, a role, multihop, GTSM, confederation membership, a blackhole agreement, an IPv6 import
default, `next_hop_self` or a shutdown message. It ran with the defaults, and what `ironbgpd check`
would have warned about was only in the daemon's log.

- **`AddPeerRequest`** has all of these, with the meaning and the validation of the config file.
  Only `is_rr_client` still needs the file. Requests without the new fields behave as before.
- **`AddPeerResponse.warnings`** says what `ironbgpd check` would warn about; `ironbgp peer add`
  prints it.
- **`GetFeatures`** lists `FEATURE_PEER_SETTINGS = 9`. `ironbgp-client` sends a new setting only to
  a daemon that has it. `add_peer` now returns `AddPeerOutcome` (**breaking**), and
  `AddPeerParams::new` gives the defaults.
- **The sidecar has format version 3**, written only when a saved peer has `ebgp_multihop`,
  `ttl_security_hops`, `idle_hold_time`, `max_idle_hold_time` or `automatic_retry_limit`. An older
  build that reads the version refuses such a file as newer; any other file it reads as before.
- **`AddPeer` refuses an `import_default` or `export_default` value it does not know.** It read one
  as unset, and gave the peer the default instead.
- The config reference had `role = "customer"` and `"rs_client"` the wrong way round. RFC 9234 §4
  names the role of the local AS, which is what the daemon did. It also said that KEEPALIVEs are
  sent with a hold time of 0; RFC 4271 §4.4 forbids it.

Tests: each setting against the config file's; what the session and the routing state do with it,
as added and after a restart from the sidecar; and on the wire with the real binary (OPEN, TTL,
retry, stale timer, shutdown message).
