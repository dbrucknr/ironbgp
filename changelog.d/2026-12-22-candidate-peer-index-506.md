## 2026-12-22 (ironbgp-rib, ironbgpd: Loc-RIB candidates name their peer by a 4-byte index — part of #506)

The Loc-RIB names each candidate route's peer by a 4-byte index instead of its 17-byte
address, and stores a prefix's single candidate without a list allocation of its own
(ADR-104): at 20,000 prefixes, 81.6 bytes a prefix with one candidate instead of 113.6,
and 26.2 bytes a route-peer with 8 peers instead of 42.2. An index is reused only once no
candidate names it. Best-path selection still breaks ties by the peer's BGP Identifier and
address. A reference model of the old structure is compared with the new by a property
test and a fuzz target. New gauge `ironbgpd_rib_peer_slots{afi, state}`, judged by the
soak; with the `invariants` feature the daemon audits the slots each heartbeat.
