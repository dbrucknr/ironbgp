## 2026-11-30 (pathvector-session: shutdown message truncation keeps valid UTF-8)

`encode_shutdown_message` cut a long `shutdown_message` at exactly 128 octets,
even in the middle of a multi-byte character, so the Shutdown Communication
could go out as invalid UTF-8. RFC 9003 §2 says the field "MUST be encoded
using UTF-8", and a receiver "MUST NOT interpret invalid UTF-8 sequences";
`decode_shutdown_message` returned `None` for such a message. It now keeps the
whole characters that fit in 128 octets, so the result can be up to three
octets shorter. The limit is unchanged: RFC 9003 §3 allows 255 octets only
toward a peer known to support RFC 9003. Tests:
`test_rfc9003_truncation_does_not_split_a_character`,
`test_rfc9003_truncation_at_every_offset_into_a_character` and the property
test `prop_rfc9003_encode_keeps_longest_whole_character_prefix`.
