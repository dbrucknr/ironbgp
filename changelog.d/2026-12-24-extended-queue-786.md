## 2026-12-24 (ironbgpd: an urgent change waits behind 64 KiB of UPDATEs, not 330 KB, for a peer with Extended Messages — issue #786)

A session's queue holds 16 UPDATEs, sized as 64 KiB at 4,096 octets each. To a
peer that takes Extended Messages (RFC 8654; FRR does by default) UPDATEs were
filled to about 20 KB, so a block made during a load waited behind about
330 KB when the router read slowly. UPDATEs are now filled to 4,096 octets
whatever the peer takes; larger ones go only where a route's attributes need
them (RFC 8654 §5: "conservative in their application and use").

Tests: the queue's octets through the pump, with the old filling as the
control; prefixes with large attributes still share an UPDATE. ADR-022 has the
measurements.
