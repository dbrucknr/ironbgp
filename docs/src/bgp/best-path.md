# Choosing the best path

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md), and
> the glossary entries for [best path](../glossary.md#best-path),
> [Adj-RIB-In](../glossary.md#adj-rib-in) and [Loc-RIB](../glossary.md#loc-rib).

> **Stub:** this page is an outline; see the PR's stub list.

A speaker can hear about the same [prefix](../glossary.md#prefix) from several
peers. It keeps everything it hears, then picks one
[best path](../glossary.md#best-path) per prefix to use and to pass on.

- Outline: the three tables ([Adj-RIB-In](../glossary.md#adj-rib-in),
  [Loc-RIB](../glossary.md#loc-rib), [Adj-RIB-Out](../glossary.md#adj-rib-out)),
  why a route can be stored but not usable, and the order of the tie-breakers in
  plain words.

## How it works

- Outline: policy assigns a degree of preference; unusable routes (next hop
  cannot be reached, own AS in the path) drop out; ties are broken by AS_PATH
  length, ORIGIN, MED within one neighbouring AS, eBGP over iBGP, interior cost
  to the next hop, lowest BGP Identifier, lowest peer address.
- Outline: ironbgp's own numbering of these steps and its two additions that
  are not RFC 4271 steps (locally originated routes first; older eBGP route
  preferred), from the
  [ironbgp-rib compliance table](../gen/rfc/ironbgp-rib.md).
- Outline: how ironbgpd resolves next hops through the kernel routing table
  (`next_hop_table`), linking
  [crates/ironbgpd/README.md, Kernel routing tables](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#kernel-routing-tables).

**Where ironbgp differs from other daemons.** ironbgp prefers the older of two
otherwise equal eBGP routes before it compares BGP Identifiers. RFC 4271 has no
such step, and ironbgpd has no setting to turn it off
([#73](https://github.com/dbrucknr/ironbgp/issues/73)). Two consequences,
measured beside BIRD, FRR and GoBGP
([reference scenarios](../gen/results/headtohead.md#reference-scenarios---mode-reference)):

- The route that arrived first stays best, whatever the identifiers. RFC 5004 §3
  allows that. FRR and GoBGP do the same by default, and have a setting for
  RFC 4271's order.
- If the best route is announced again and now ties with an older one, ironbgp
  moves to the older one. Neither RFC allows that: it is a defect. GoBGP does
  the same by default; FRR keeps the route it had selected.

## The precise rules

Already verified against the RFC text, to be expanded:

- RFC 4271 §3.2: the RIB "consists of three distinct parts": Adj-RIBs-In,
  Loc-RIB and Adj-RIBs-Out; the Loc-RIB's next hops "MUST be resolvable via the
  local BGP speaker's Routing Table".
- RFC 4271 §9.1: three phases (degree of preference; selection into the
  Loc-RIB; dissemination). The preference function "SHALL NOT use any of the
  following as its inputs: the existence of other routes, the non-existence of
  other routes, or the path attributes of other routes."
- RFC 4271 §9.1.2: a route whose NEXT_HOP "is not resolvable, or … would become
  unresolvable if the route was installed in the routing table … MUST be
  excluded"; a route with an AS loop "should be excluded". §9.1.2.1 defines
  resolvability, including that "Mutually recursive routes … fail the
  resolvability check."
- RFC 4271 §9.1.2.2 (a)–(g), applied "in the order specified": shortest AS_PATH
  (an AS_SET counts as 1); lowest ORIGIN; MED compared only between routes from
  the same neighbouring AS, a missing MED counting as 0; eBGP over iBGP; lowest
  interior cost (skipped when "no cost can be determined"); lowest BGP
  Identifier; lowest peer address.
- Amendments to cite: RFC 4456 §9 (ORIGINATOR_ID as the identifier in (f), and
  shorter CLUSTER_LIST between (f) and (g)); RFC 8212 §3 (eBGP routes without an
  import policy are not eligible); RFC 5065 §5.3 (confederations); RFC 5004 (the
  route-age step ironbgp deviates on, #73).
