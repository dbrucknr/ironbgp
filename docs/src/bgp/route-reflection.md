# Route reflection

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md),
> [Choosing the best path](best-path.md), and the glossary entries for
> [eBGP and iBGP](../glossary.md#ebgp-and-ibgp) and
> [route reflector](../glossary.md#route-reflector).

> **Stub:** this page is an outline; see the PR's stub list.

Inside one AS, a router does not pass on a route it learned from another
internal router, so normally every internal router needs a session with every
other one. A [route reflector](../glossary.md#route-reflector) is allowed to pass
those routes on, so the others only need a session with it.

- Outline: clients and non-clients; what loops look like and how two attributes
  prevent them.

## How it works

- Outline: who receives what; ORIGINATOR_ID and CLUSTER_LIST; redundant
  reflectors sharing a CLUSTER_ID; attributes a reflector must leave alone.
- Outline, ironbgpd: `is_rr_client` on an iBGP peer, `cluster_id` (default:
  `bgp_id`), and ADR-014 (a reflection loop is withdrawn) in
  [DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-014--a-route-reflection-loop-is-withdrawn-an-as_path-loop-is-stored-ineligible).

## The precise rules

Already verified against the RFC text, to be expanded:

- RFC 4456 §6: a route from a non-client is reflected "to all the Clients"; a
  route from a client is reflected "to all the Non-Client peers and also to the
  Client peers".
- RFC 4456 §7: redundant reflectors in one cluster share "a 4-byte CLUSTER_ID".
- RFC 4456 §8: ORIGINATOR_ID (type 9, optional non-transitive) carries "the BGP
  Identifier of the originator of the route in the local AS"; a router "SHOULD
  ignore a route received with its BGP Identifier as the ORIGINATOR_ID".
  CLUSTER_LIST (type 10): a reflector "MUST prepend the local CLUSTER_ID"; if its
  own CLUSTER_ID is in the list "the advertisement received SHOULD be ignored".
  ironbgpd makes the first check on every internal session and the second only
  when it is a reflector.
- RFC 4456 §9: amends the RFC 4271 §9.1.2.2 tie-breakers (ORIGINATOR_ID as the
  identifier in step f; prefer the shorter CLUSTER_LIST between f and g).
- RFC 4456 §10: a reflector "SHOULD NOT modify the following path attributes:
  NEXT_HOP, AS_PATH, LOCAL_PREF, and MED."
- RFC 7606 §7.9, §7.10: error handling for ORIGINATOR_ID and CLUSTER_LIST. From
  an external neighbor (and, in ironbgp, a confederation member: ADR-059) the
  attribute is discarded; a malformed one from an internal neighbor withdraws the
  route, and an empty CLUSTER_LIST is malformed (#406).
