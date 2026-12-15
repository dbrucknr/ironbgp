## 2026-12-14 (ironbgpd: maps keyed by a configured peer's address hash with ahash, not SipHash — issue #522)

The daemon's thirty-odd maps and sets keyed by a peer's address (policies, Adj-RIBs,
update senders, outbound queues, capability sets, RIB gauges, max-prefix state, and the
MRAI tracker's per-peer maps) hashed with the standard SipHash, which several of them
paid for every prefix imported or sent. They now use `ahash::RandomState`, keyed at
random for each process, through `daemon::state::PeerMap`/`PeerSet`. Only maps whose
keys come from configuration (the file, or the authenticated management API) switch: a
connection from an address that is not a configured peer is closed before any of them
holds it. Maps whose keys the network chooses (`incoming_senders`, anything keyed by a
prefix or a path) keep SipHash. ADR-092 records the rule. `ahash` was already a
dependency of `ironbgp-rib`; no crate is added to `Cargo.lock`.

On the inbound measurement workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes, applied through `DaemonState::on_route_update`; the ignored
test `daemon::tests::import_workload::import_workload` from #589), user-space
instructions fell from 13.497G to 12.341G (−8.6%; three interleaved runs each, spread
under 0.05%).

Test: `peer_maps_are_keyed_at_random` (control: a fixed-key hasher fails it).
