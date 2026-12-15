## 2026-12-15 (ironbgp-lab judge: decode UPDATEs longer than 4,096 octets — issue #287)

ironbgpd packs a large withdrawal into one RFC 8654 Extended Message when
both ends advertise the capability, which is allowed (RFC 8654 §4). tshark
4.6 does not decode such a message, so the judge failed `harness.capture`
("a BGP message without a type") on any scenario that withdrew a few
thousand routes at once: `reconnect`, and the 2.9M-route `load` that #287
needs. The runner now splits each oversized message into UPDATEs of at most
4,096 octets that say the same, and has tshark decode those at the original
message's place. A message over 4,096 octets to a peer that did not
advertise the capability fails the capture. The XRd BMP reader reports such
a PDU as a problem rather than skipping it.
