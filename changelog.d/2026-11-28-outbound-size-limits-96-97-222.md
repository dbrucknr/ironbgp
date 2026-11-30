## 2026-11-28 (session, daemon: outbound messages stay within what the peer accepts — issues #96, #97, #222)

A route with many attributes, valid from one peer, could be re-advertised to
another as an UPDATE longer than that peer accepts, which resets that session.
Nothing at the transport stopped it, and the Extended Message limit required
both sides to advertise the capability although RFC 8654 §3–4 makes it
directional.

- A route too large for one UPDATE is now withdrawn from that peer and left out
  of its Adj-RIB-Out, for IPv4 as for IPv6 (RFC 4271 §9.2, RFC 8654 §4).
  Attribute discard to make it fit is deliberately not done.
- What is accepted follows our own advertisement on that connection alone; what
  is sent follows the peer's.
- `BgpCodec` refuses to encode a message over the limit or an OPEN whose
  one-octet lengths would wrap. An over-long NOTIFICATION is cut to fit
  (RFC 8654 §5). OPEN and KEEPALIVE over 4096 octets are refused on receipt.

**Breaking, `pathvector-session`:** `BgpCodec::set_extended_message` is replaced
by `set_receive_limit` and `set_send_limit`, and `BgpReader::set_extended_message`
by `set_receive_limit`; `BgpWriter` gains `set_send_limit`. New:
`MessageSizeLimit`, `EncodeError`, `BgpMessage::encode_within`.

Tests: `tests/extended_message.rs` (real TCP, all four capability
combinations), `message::outbound_bounds_tests`, `daemon::oversized_route_tests`,
`outbound::v4_size_tests`.
