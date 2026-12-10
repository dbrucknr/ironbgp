# Receiving routes

> **You'll need to know:** [A route's lifecycle](route-lifecycle.md), [UPDATE](../glossary.md#update), [Adj-RIB-In](../glossary.md#adj-rib-in), [best path](../glossary.md#best-path).

> **Stub:** this page is an outline of what it will cover. Until it is written, the sources below are authoritative.

**In short.** How an UPDATE from a peer becomes a route ironbgpd uses and passes on.

## How it works (planned)

- Framing and decoding: the `ironbgp-session` codec and RFC 7606 treat-as-withdraw (see [Sessions and UPDATEs](../bgp/sessions-and-updates.md)).
- The FSM turning a message into a route update; the per-peer session task, the per-session forwarder (`forward_events`, `daemon/event_loop/forward.rs`) and the single event channel.
- `on_route_update` → `apply_update` → `process_update` (`crates/ironbgpd/src/daemon/route.rs`): the ingress gate (`daemon/ingress.rs`), Adj-RIB-In, import policy (`ImportPipeline` in `daemon/import.rs`; RFC 8212 default for eBGP), Loc-RIB and best path (`select_best_among`, RFC 4271 §9.1).
- Batching session events under bounded lock holds (ARCHITECTURE.md, Management plane; #107).
- Propagation of the resulting best-path changes (back to [A route's lifecycle](route-lifecycle.md), steps 3 and 4).

## Sources

- [ARCHITECTURE.md, Inbound route path](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md#inbound-route-path)
