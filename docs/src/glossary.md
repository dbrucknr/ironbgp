# Glossary

> **You'll need to know:** nothing. Start here if a word on another page is
> new to you. Each entry gives a plain meaning first, then, where it matters,
> the defining document.

Terms are in alphabetical order. "RFC 4271 §1.1" means section 1.1 of
[RFC 4271](https://www.rfc-editor.org/rfc/rfc4271), the BGP-4 specification.

## Address family

The kind of address a route is for, such as IPv4 unicast or IPv6 unicast, identified on the wire by a pair of numbers (AFI and SAFI). The two sides of a session agree in their [OPEN](#open) messages which families they will exchange (RFC 4760).

## Adj-RIB-In

The routes a [peer](#peer) has sent, kept as received, before this router's
import policy has looked at them. There is one per peer. RFC 4271 §1.1: "The
Adj-RIBs-In contains unprocessed routing information that has been advertised
to the local BGP speaker by its peers."

## Adj-RIB-Out

The routes this router will advertise to one particular peer, after export
policy. There is one per peer. RFC 4271 §1.1: "The Adj-RIBs-Out contains the
routes for advertisement to specific peers by means of the local speaker's
UPDATE messages."

## AS_PATH

A [path attribute](#path-attribute) listing the
[autonomous systems](#autonomous-system-as) a route has passed through. A
router that sees its own AS in it knows the route has looped. RFC 4271 §5.1.2:
"This attribute identifies the autonomous systems through which routing
information carried in this UPDATE message has passed."

## Attribute discard

The mildest of RFC 7606's reactions to a malformed [path attribute](#path-attribute): that attribute is dropped and the rest of the [UPDATE](#update) is processed normally (RFC 7606 §2). See also [treat-as-withdraw](#treat-as-withdraw).

## Autonomous System (AS)

A network run by one organisation that presents one routing policy to the
rest of the internet, identified by an AS number. RFC 4271 §1.1 stresses that
"the administration of an AS appears to other ASes to have a single coherent
interior routing plan". Examples in this book use the documentation numbers
64496–64511 (RFC 5398).

## Back-pressure

What happens when a stage of a pipeline is slower than the one feeding it: its
bounded queue fills, and the stage in front waits instead of piling up work.
The wait travels back towards the source, ultimately to the peer through TCP.
See [the flow model](how/flow-model.md).

## Best path

When several routes reach the same [prefix](#prefix), the one the router
chooses to use and pass on. BGP's choice is defined as the Decision Process,
RFC 4271 §9.1; its result goes into the [Loc-RIB](#loc-rib).

## BGP

Border Gateway Protocol, the protocol routers use to tell each other which
addresses they can reach. Version 4 is defined by RFC 4271. A program that
speaks it is a "BGP speaker" (RFC 4271 §1.1). pathvector is a BGP speaker;
its daemon is `pathvectord`.

## BGP Identifier

A 32-bit, non-zero number that names a BGP speaker, usually written like an IPv4 address (`bgp_id` in pathvectord's configuration). It is carried in [OPEN](#open), decides which connection survives when two speakers connect to each other at once, and is a late tie-breaker in [best-path](#best-path) selection, lowest winning (RFC 6286; RFC 4271 §9.1.2.2 (f)).

## BLACKHOLE

A well-known [community](#community), written 65535:666, that a route can
carry to ask the receiving network to drop traffic to that prefix. RFC 7999
§2: it is "an advisory qualification to drop any traffic being sent towards
this prefix", and §3.1: "Accepting and honoring the BLACKHOLE community, or
ignoring it, is a choice that is made by each operator."

## BMP

BGP Monitoring Protocol (RFC 7854): a router sends a copy of what its BGP
sessions carry to a monitoring station. "BMP is not suitable for use as a
routing protocol." `pathvector-bmp` is a station; see [BMP](dev/bmp.md).

## Bound

A fixed limit in the code: a queue capacity, batch size, timeout, retry count or message size. In pathvector every bound states the invariant it protects and what happens when it is reached; a bound may affect performance, never correctness ([engineering principles](https://github.com/dbrucknr/pathvector/blob/main/ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages)).

## Capability

A feature a BGP speaker announces in its [OPEN](#open) message, such as
4-octet AS numbers or [Graceful Restart](#graceful-restart). RFC 5492 defines
the mechanism, so that new features can be advertised "without requiring that
BGP peering be terminated".

## Cease

The [NOTIFICATION](#notification) error code (6) a speaker sends to end a session on purpose rather than because of an error. Its subcode says why, for example Administrative Shutdown or Maximum Number of Prefixes Reached (RFC 4486). See also [Hard Reset](#hard-reset).

## Community

A tag on a route that networks use to agree what to do with it (for example,
"do not export", or "drop traffic"). RFC 1997 defines the COMMUNITIES
attribute as "a set of four octet values, each of which specify a community",
usually written `AS:value`, such as 64496:666. Large communities (RFC 8092)
are 12-octet values.

## Controller

In this book: the program that tells pathvectord which routes to originate,
through its gRPC [management API](dev/api.md). In a blocking deployment it is
the system that decides which addresses to block. It is not part of
pathvector.

## Daemon

A program that runs in the background as a service. `pathvectord` is
pathvector's BGP daemon; `pathvector` is the command-line tool that talks to
it.

## Discard route

A route whose packets the router drops instead of forwarding, also called a
null route. Destination-based remote triggered black hole filtering (RFC 5635
§3.1) installs a discard route on each edge router and uses BGP to point a
blocked address at it. See [Start here](start/index.md).

## eBGP and iBGP

A BGP session between routers in different [autonomous
systems](#autonomous-system-as) is external BGP (eBGP); one between routers in
the same AS is internal BGP (iBGP) (RFC 4271 §1.1). Several rules differ
between them, for example how [AS_PATH](#as_path) and [next hop](#next-hop) are
updated. pathvector rejects routes from and to eBGP peers unless policy accepts
them (RFC 8212).

## End-of-RIB

A marker [UPDATE](#update) that says "that was my whole table". RFC 4724 §2:
it indicates "the completion of the initial routing update after the session
is established". For IPv4 unicast it is an UPDATE of the minimum length; for
other address families, an UPDATE containing only an empty MP_UNREACH_NLRI.

## Export policy

The rules that decide which routes a [peer](#peer) may be sent, and may change them on the way out. When no rule matches, pathvectord rejects for eBGP peers and accepts for iBGP peers, unless the peer's `export_default` says otherwise (RFC 8212).

## FIB

Forwarding Information Base: the table a router actually uses to forward
packets, built from the routes it has chosen. On Linux, pathvectord can install
its chosen routes into a kernel routing table (`pathvector-sys`, rtnetlink).

## Finite state machine (FSM)

The set of states a BGP [session](#session) moves through: Idle, Connect,
Active, OpenSent, OpenConfirm and Established (RFC 4271 §8.2.2). Routes are only
exchanged in Established.

## Forwarding State bit (F bit)

A per-[address-family](#address-family) flag in the [Graceful Restart](#graceful-restart) capability meaning "my forwarding state for these routes was preserved through the restart". When it is clear, the peer removes the [stale routes](#stale-route) it kept as soon as the session returns (RFC 4724 §4.2).

## Graceful Restart

A [capability](#capability) that lets a peer keep forwarding with a
restarting speaker's routes for a while instead of dropping them at once
(RFC 4724). Its Restart State (R) and Forwarding State (F) bits are defined in
RFC 4724 §3; RFC 8538 extends it. See the [BGP chapter](bgp/index.md).

## gRPC

The remote-procedure-call protocol pathvectord's management API uses. Its calls and messages are defined in [`proto/pathvector/v1/management.proto`](https://github.com/dbrucknr/pathvector/blob/main/proto/pathvector/v1/management.proto).

## Hard Reset

A [Cease](#cease) NOTIFICATION with subcode 9 that wraps another NOTIFICATION (RFC 8538 §3.1). When both sides set the "N" bit in their [Graceful Restart](#graceful-restart) capability, it is the NOTIFICATION that makes the peer drop the sender's routes; any other NOTIFICATION leaves them kept as [stale](#stale-route).

## Hold time

How long a BGP speaker waits without hearing from its peer before it ends the
session. RFC 4271 §4.2: "Hold Time MUST be either zero or at least three
seconds." [KEEPALIVE](#keepalive) messages keep it from expiring.

## KEEPALIVE

A small message a BGP speaker sends to show it is still there. RFC 4271 §4.4:
"KEEPALIVE messages are exchanged between peers often enough not to cause the
Hold Timer to expire."

## Liveness and readiness

Two separate health questions a supervisor asks a service. Liveness: is the process working at all, or should it be restarted? Readiness: should work be sent to it now? pathvectord answers them at `/livez` and `/readyz`; being ready says nothing about whether any BGP peer is up. See [Health and monitoring](deploy/health.md).

## LOCAL_PREF

A [path attribute](#path-attribute) (type 5) giving how strongly this [AS](#autonomous-system-as) prefers a route; higher wins. It is exchanged only between speakers inside one AS: it is not sent to eBGP peers, and one received from an eBGP peer is ignored (RFC 4271 §5.1.5). pathvector treats a missing value as 100 in best-path selection.

## Longest-prefix match

How a router picks among routes that all contain a packet's destination: the
most specific one (the longest prefix) wins. RFC 1812 §5.2.4.3 gives the
example of 10.144.2.5 matching 10.144.2.0/24, 10.144.0.0/16 and 10.0.0.0/8,
where only 10.144.2.0/24 is kept "because its prefix length is longest".

## Loc-RIB

The routes this router has chosen as [best paths](#best-path). RFC 4271 §1.1:
"The Loc-RIB contains the routes that have been selected by the local BGP
speaker's Decision Process."

## MED

MULTI_EXIT_DISC, an optional [path attribute](#path-attribute) (type 4). A neighbouring AS uses it to hint which of several links into it to prefer; lower wins, and it is compared only between routes from the same neighbouring AS (RFC 4271 §5.1.4, §9.1.2.2 (c)).

## MRAI

Minimum Route Advertisement Interval: the shortest time between two announcements of the same prefix to the same peer (RFC 4271 §9.2.1.1). pathvectord applies 30 seconds to eBGP peers only, and never delays a [withdrawal](#withdrawal).

## Next hop

The address a router should send packets to for a route's destinations. In
BGP it is the NEXT_HOP attribute, RFC 4271 §5.1.3: "the (unicast) IP address
of the router that SHOULD be used as the next hop to the destinations listed
in the Network Layer Reachability Information field".

## NLRI

Network Layer Reachability Information (RFC 4271 §1.1): the list of
[prefixes](#prefix) an [UPDATE](#update) is about. IPv6 and other families
carry theirs in the MP_REACH_NLRI attribute (RFC 4760).

## NO_EXPORT and NO_ADVERTISE

Well-known [communities](#community) from RFC 1997. NO_EXPORT means the route must not be sent outside the AS (or confederation); NO_ADVERTISE means it must not be sent to any peer. NO_EXPORT_SUBCONFED also keeps it from other members of a confederation.

## NOTIFICATION

The message a BGP speaker sends when something is wrong, just before it
closes the session. RFC 4271 §4.5: "A NOTIFICATION message is sent when an
error condition is detected. The BGP connection is closed immediately after
it is sent."

## OPEN

The first message on a BGP connection, carrying the sender's AS, proposed
[hold time](#hold-time), BGP Identifier and [capabilities](#capability).
RFC 4271 §4.2: "After a TCP connection is established, the first message sent
by each side is an OPEN message."

## ORIGIN

A mandatory [path attribute](#path-attribute) saying how the route first entered BGP: IGP (0), EGP (1) or INCOMPLETE (2) (RFC 4271 §5.1.1). Lower is preferred in [best-path](#best-path) selection.

## Origination

Announcing a route that this speaker itself creates, rather than one learned
from a peer. pathvectord originates the routes a [controller](#controller)
asks for through `OriginationService`; they appear in its Loc-RIB with the
peer `local`.

## Path attribute

A piece of information attached to a route in an [UPDATE](#update), such as
ORIGIN, [AS_PATH](#as_path), [NEXT_HOP](#next-hop) or COMMUNITIES (RFC 4271
§5).

## Peer

The router at the other end of a BGP [session](#session) (also "neighbor").

## Prefix

A block of IP addresses written as an address and a length, such as
198.51.100.0/24 (the 256 addresses 198.51.100.0–198.51.100.255) or
198.51.100.7/32 (one IPv4 address). IPv6 prefixes work the same way, such as
2001:db8::/32.

## Prometheus metrics

Named numbers, optionally with labels (such as `peer="192.0.2.2"`), published as text over HTTP in the format of Prometheus, a widely used monitoring system that collects them by fetching ("scraping") the endpoint. pathvectord serves them at `/metrics` when `metrics_port` is set.

## Replay

After pathvectord restarts, a [controller](#controller) sends its whole set of originated routes again, because pathvectord does not restore them itself. The `CompleteReplay` call tells the daemon the replay is complete.

## Restart Time

The number of seconds, stated in a speaker's [Graceful Restart](#graceful-restart) capability, for which its peer may keep its routes after the session drops (RFC 4724 §3). In pathvectord it is `[daemon] graceful_restart_time`, capped at 4095, the largest value the field can hold.

## RIB

Routing Information Base (RFC 4271 §1.1): a router's tables of routes. BGP
describes three, the [Adj-RIB-In](#adj-rib-in), [Loc-RIB](#loc-rib) and
[Adj-RIB-Out](#adj-rib-out) (RFC 4271 §3.1, detailed in §3.2).

## ROA

Route Origin Authorization: a signed statement from the holder of an address
block that an AS may originate routes for it. RFC 9582: "a means of verifying
that an IP address block holder has authorized an Autonomous System (AS) to
originate routes to one or more prefixes within the address block."

## Route

A destination and how to get there. RFC 4271 §1.1: "A unit of information that
pairs a set of destinations with the attributes of a path to those
destinations." In BGP the destinations are one [prefix](#prefix).

## Route refresh

A message (ROUTE-REFRESH, RFC 2918) asking a peer to send its routes for one
[address family](#address-family) again, without resetting the session. A
router uses it to apply a changed import policy to routes it has already
filtered. pathvectord answers one with a [table walk](#table-walk) for that
peer (`fn on_route_refresh` in
[`crates/pathvectord/src/daemon/route_refresh.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/route_refresh.rs)).

## Route reflector

An iBGP speaker allowed to pass routes learned from one internal peer to
another, so that not every internal router has to peer with every other
(RFC 4456 §5 calls such a speaker a "route reflector" (RR)).

## Router

A device that forwards packets between networks, choosing where each goes by
looking up its destination address in its [FIB](#fib).

## RPKI

Resource Public Key Infrastructure: signed records of who holds which
addresses and AS numbers. Routers use it to check that the AS originating a
route is authorized to (Route Origin Validation, RFC 6811), with the outcomes
Valid, Invalid and NotFound.

## RTR

The RPKI-to-Router protocol (RFC 8210, version 1; RFC 6810, version 0), by
which a router fetches validated RPKI data from a trusted cache.
`pathvector-rpki` implements the router side.

## Session

A BGP connection between two speakers: a TCP connection (BGP listens on port
179, RFC 4271 §3) on which they exchange [OPEN](#open), then
[UPDATE](#update), [KEEPALIVE](#keepalive) and, at the end, possibly a
[NOTIFICATION](#notification).

## Stale route

A route a router keeps from a peer whose session ended, under [Graceful Restart](#graceful-restart). It is still used for forwarding, but is removed if the peer does not send it again before its [End-of-RIB](#end-of-rib) or before a timer runs out (RFC 4724 §4.2).

## Table walk

How pathvectord sends a whole table to a peer: a cursor visits the [Loc-RIB](#loc-rib)'s prefixes in order, a few at a time, instead of copying the table ([ADR-022](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds)). It is used when a session comes up, when an export policy changes, and for ROUTE-REFRESH.

## Treat-as-withdraw

RFC 7606's reaction to most malformed [UPDATEs](#update): every route the UPDATE announces is handled as if it had been [withdrawn](#withdrawal), and the session stays up (RFC 7606 §2). It replaced RFC 4271's session reset for most attribute errors.

## UPDATE

The BGP message that carries routes: [withdrawals](#withdrawal), [path
attributes](#path-attribute) and the [NLRI](#nlri) they apply to. RFC 4271 §4.3:
"UPDATE messages are used to transfer routing information between BGP peers."

## Withdrawal

Telling a peer that a route previously sent is no longer available. RFC 4271
§3.1 gives three ways: listing the prefix in an UPDATE's WITHDRAWN ROUTES
field, sending a replacement route for the same prefix, or closing the
session, which "implicitly removes all routes the pair of speakers had
advertised to each other from service".
