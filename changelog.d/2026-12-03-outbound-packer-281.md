## 2026-12-03 (pathvectord: split the UPDATE packer from the sender — issue #281, part 1)

Internal refactor with no change in behaviour. `flush_updates` and
`flush_updates_v6` now drain a lazy packer (`UpdatePackerV4` /
`UpdatePackerV6`, an iterator of UPDATEs) through `send_updates`, with the same
`try_send`, metrics and `PeerStalled` handling as before. Each UPDATE is built
only when it is about to be sent, so a full channel stops the building as it
did before, and memory stays at one UPDATE plus the grouped prefixes. Each
packed UPDATE carries the prefixes it covers. `pack_updates` /
`pack_updates_v6` take an optional message limit and return what they left
out as decisions; nothing calls them outside tests yet. The End-of-RIB markers
have builders of their own (`eor_ipv4`, `eor_ipv6`). This prepares paced
delivery for #281.

New tests apply the packed UPDATEs, encoded and decoded, to a model peer
(RFC 4271 §3.1). They check three things: the peer ends with the table the
decisions imply; every message fits 4,096 octets or, with RFC 8654, 65,535;
and packing with a limit, then its remainder, gives exactly the unlimited
packing. Another test checks that a flush builds no UPDATE after the channel
refuses one.
