## 2026-12-04 (pathvectord: a peer's `shutdown_message` is checked like the daemon's — issue #341)

`[[peers]] shutdown_message` was a plain string. One longer than 128 bytes was
cut to the whole characters that fit when it was sent, and one with a control
character went on the wire as it was; `pathvectord check` only warned about
the length. It is now the same `ShutdownMessage` type as `[daemon]
shutdown_message`, so a start and `pathvectord check` refuse, with the line,
a value over 128 UTF-8 octets (RFC 9003 §3: "SHOULD NOT be longer than 128
octets" toward a peer not known to support it; §2 counts octets) or with a
control character (RFC 9003 §6: a crafted message could appear as additional
syslog lines). Tests: `a_peers_shutdown_message_is_at_most_128_octets`,
`a_peers_shutdown_message_is_measured_in_utf8_octets`,
`a_peers_shutdown_message_cannot_carry_a_control_character`,
`a_peers_shutdown_message_that_rfc_9003_allows_is_kept_as_written`
(`config.rs`) and `a_peers_shutdown_message_that_rfc_9003_rules_out_is_refused_by_both`
(`tests/check_command.rs`).
