## 2026-12-25 (ironbgp-session: an UPDATE emptied by attribute discard is no End-of-RIB)

A peer's UPDATE with no routes and one attribute that is discarded (RFC 7606 §2), such as a
malformed ATOMIC_AGGREGATE, reached the daemon with nothing in it and was taken for an End-of-RIB
marker. After a graceful restart that removes the peer's routes that it has not sent again yet,
and it can end the wait before route selection early. RFC 4724 §2 defines the marker by the message
received, which was longer. Such an UPDATE is now logged and counted as malformed, as before, and
goes no further; the session stays up and the hold timer restarts.
