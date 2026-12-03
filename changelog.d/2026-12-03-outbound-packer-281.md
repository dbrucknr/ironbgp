## 2026-12-03 (pathvectord: split the UPDATE packer from the sender — issue #281, part 1)

Internal refactor with no change in behaviour. `flush_updates` and
`flush_updates_v6` now pack the decisions into UPDATEs first
(`pack_updates` / `pack_updates_v6`), then put them on the peer's channel
(`send_updates`) with the same `try_send`, metrics and `PeerStalled` handling
as before. Each packed UPDATE carries the prefixes it covers, and the packer
takes an optional message limit that returns what it left out as decisions.
The End-of-RIB markers have builders of their own (`eor_ipv4`, `eor_ipv6`).
This prepares paced delivery for #281; nothing calls the limit yet.

New tests apply the packed UPDATEs, encoded and decoded, to a model peer
(RFC 4271 §3.1): the peer ends with the table the decisions imply, every
message fits 4,096 octets or, with RFC 8654, 65,535, and packing with a limit
and then its remainder gives exactly the unlimited packing.
