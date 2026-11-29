## 2026-11-28 (client: TCP MD5 password no longer printed by Debug, breaking API change — issue #118)

**Breaking (pre-1.0):** `pathvector_client::types::AddPeerParams::md5_password`
is now `Option<Md5Password>`, not `Option<String>`. Build one with
`Md5Password::new("…")?` or `"…".parse()?`; read it back with
`expose_secret()`. Consequences:

- An empty or over-80-byte password is refused where it is constructed.
  `add_peer` no longer returns `INVALID_ARGUMENT` for `Some("")`, which can no
  longer be written.
- With the client's `serde` feature, deserializing parameters that hold `""`
  or an over-long password now fails. The serialized form of a valid password
  is unchanged: a plain string, **in clear text**.

`AddPeerParams` derived `Debug` over a `String`, so `{:?}` printed the TCP MD5
key. The generated `AddPeerRequest` did too, on both sides of the gRPC API.
Both now redact it. `pathvector peer add --md5-password` parses into the same
type and no error it reports quotes the value.

`Md5Password` lives in a new leaf crate, `pathvector-credentials`, with no
required dependencies. The daemon's own copy is gone: `pathvectord`,
`pathvector-client` and `pathvector-sys` share one definition and one 80-byte
limit (Linux `TCP_MD5SIG_MAXKEYLEN`; RFC 2385 §4.5 asks for at least that).
Deserializing a password from JSON no longer lets the parser quote a
non-string value in its error.

The bytes sent to the daemon and used to sign TCP segments are unchanged, as
are the config file and dynamic-peer sidecar formats.

Proven by `debug_of_add_peer_params_never_contains_the_key` (failed before the
fix), `prop_debug_output_does_not_depend_on_the_key`,
`the_server_receives_the_password_unchanged`,
`prop_add_peer_request_debug_never_depends_on_the_password`,
`boundaries_are_0_1_80_and_81_bytes` and
`peer_add_over_long_md5_password_is_not_echoed`.
