## 2026-11-30 (pathvectord: securing the management API — issue #232)

**Breaking change to the default exposure.** The gRPC management API listened on
`0.0.0.0` in plaintext with reflection on and no authentication, so any host
that could reach `grpc_port` could add and remove peers, change policy and
originate or withdraw routes.

* It now listens on `127.0.0.1`, where plaintext keeps working.
* New `[daemon.management]`: `address`, `reflection` (default `false`),
  `allow_insecure`, and `tls`. A non-loopback address without mutual TLS or
  `allow_insecure = true` stops startup, before any socket or kernel change.
* Mutual TLS identifies a client by a DNS or URI Subject Alternative Name.
  `write_clients` may change state, `read_clients` may only inspect, and any
  other certificate is denied every call. Every RPC is classified as read or
  write, a test fails when one is not, and an unclassified one needs write
  access.
* `pathvector-client` gains `ClientTls` and `PathvectorClient::connect_tls`
  (`connect` is unchanged), `ConnectError::Tls`, and a `test-util` feature that
  generates test certificates. The CLI and dashboard gain `--tls-ca`,
  `--tls-cert`, `--tls-key` and `--tls-server-name`.

**Upgrading.** Remote clients and published container ports stop working until
you set `[daemon.management] address` and configure mutual TLS, or
`allow_insecure = true` to keep the old unauthenticated exposure. Tools that
used reflection need `reflection = true` or the `.proto` file. Clients on the
same host need no change. Certificates and client lists are read only at
startup, so rotating them takes a restart, which drops every BGP session (a
client certificate renewed under the same name and CA needs none). See "Securing the management API" in
`pathvectord/README.md`.

Tests: `pathvectord/src/management/` runs the server over real sockets and
checks that read-only, unlisted, wrong-CA, certificate-less and plaintext
callers leave routing state unchanged; `pathvector-e2e/tests/management_security.rs`
does the same against a container, observing the BGP peer;
`pathvectord/tests/certificate_rotation.rs` follows the documented rotation
procedures against the daemon binary. The Prometheus
endpoint is unchanged and still listens on `0.0.0.0`.
