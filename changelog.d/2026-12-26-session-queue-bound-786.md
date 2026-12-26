## 2026-12-26 (docs: the session's queue is bounded in messages, not at 64 KiB — issue #786)

ADR-022, ADR-082, the flow model and the comment on `UPDATE_CHANNEL` said or implied that a change waits behind at
most 64 KiB in the session's queue. That holds for UPDATEs of 4,096 octets. To a peer with Extended Messages the 16
UPDATEs may be up to 1 MiB, and are about 330 KB during a dump of IPv4 /32s. The documents now say so. The behaviour is
unchanged; bounding the queue in octets stays open in #786.
