## 2026-12-18 (ironbgp-session: malformed UPDATEs are counted, and a peer can no longer flood the log with them — issue #596)

Every malformed path attribute (RFC 7606) wrote a WARN line, and nothing counted them, so a
peer, or a table with many AS_SET routes, decided how much was logged.

- **New metric:** `ironbgp_session_malformed_attributes_total{peer, type_code, action}` counts
  every error. Types the daemon does not know share `type_code="other"`.
- **Bounded lines:** the first five errors in any hour from each peer are logged in full, the
  rest in one summary every ten minutes. At most 11 lines an hour, and a reconnect does not
  renew them (ADR-097). DEBUG has every error.
- **The line says more:** it has the prefixes and the message (the first 512 octets; DEBUG has
  it whole), as RFC 7606 §6 asks.

**If you parse this line:** `policy` is now `action`, with the metric's values; `peer` no
longer has a port; and the target is `ironbgp_session::transport::malformed_log`.

In the crate's API, `MalformedUpdate` has a new field `wire`, and `BgpMessage::MalformedUpdate`
holds it boxed. How a malformed UPDATE is handled has not changed.
