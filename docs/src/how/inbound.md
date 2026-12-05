# Receiving routes

> **You'll need to know:** [A route's lifecycle](route-lifecycle.md), [UPDATE](../glossary.md#update), [Adj-RIB-In](../glossary.md#adj-rib-in), [best path](../glossary.md#best-path).

> **Stub:** this page is an outline of what it will cover. Until it is written, the sources below are authoritative.

**In short.** How an UPDATE from a peer becomes a route pathvectord uses and passes on.

## How it works (planned)

- Framing and decoding: the `pathvector-session` codec and RFC 7606 treat-as-withdraw (see [Sessions and UPDATEs](../bgp/sessions-and-updates.md)).
- The FSM turning a message into a route update; the per-peer session task and the single event channel.
- `handle_update`: Adj-RIB-In, import policy (RFC 8212 default for eBGP), Loc-RIB and best path (RFC 4271 §9.1).
- Batching session events under bounded lock holds (ARCHITECTURE.md, Management plane; #107).
- Propagation of the resulting best-path changes (back to [A route's lifecycle](route-lifecycle.md), steps 3 and 4).

## Sources

- [ARCHITECTURE.md, Inbound route path](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md#inbound-route-path)
