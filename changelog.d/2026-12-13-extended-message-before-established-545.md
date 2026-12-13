## 2026-12-13 (ironbgp-session: the Extended Message receive limit applies from OpenSent — issue #545)

RFC 8654 §6 raises the receive limit to 65,535 octets "if the receiver has
advertised the BGP Extended Message Capability", and a speaker advertises it by
sending its OPEN, which RFC 4271 §8.2.2 does on entering OpenSent. The limit was
raised only at Established, so an early UPDATE of more than 4,096 octets in
OpenSent or OpenConfirm got Bad Message Length (1/2) instead of the FSM Error
RFC 6608 §4 requires (5/1 or 5/2, Data `02`). Found by the independent audit in
#544 (F3). The session now sets the limit from its own OPEN whenever the FSM
moves, and on a collision candidate when our OPEN is sent on it. OPEN and
KEEPALIVE keep 4,096 octets, and what is sent still waits for the peer's
capability, at Established. Tests: `tests/extended_message.rs` (the #544 probe
and its 100-octet control, OpenSent, a peer without the capability, OPEN and
KEEPALIVE over 4,096, the send side, and the property
`every_phase_type_and_length_gets_the_required_response`);
`rfc8654_the_receive_limit_is_raised_once_our_open_is_sent`,
`a_candidates_receive_limit_follows_the_open_sent_on_it`.
