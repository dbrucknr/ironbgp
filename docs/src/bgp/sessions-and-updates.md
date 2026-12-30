# Sessions and UPDATEs

> **You'll need to know:** [BGP for ironbgp operators](index.md), and the
> glossary entries for [BGP](../glossary.md#bgp), [prefix](../glossary.md#prefix)
> and [Autonomous System](../glossary.md#autonomous-system-as).

Two [BGP](../glossary.md#bgp) speakers talk over one long-lived TCP connection,
called a [session](../glossary.md#session). They use four kinds of message:

- [OPEN](../glossary.md#open) introduces each side: who it is, which
  [AS](../glossary.md#autonomous-system-as) it belongs to, and which optional
  features ([capabilities](../glossary.md#capability)) it supports.
- [KEEPALIVE](../glossary.md#keepalive) says "I'm still here". If nothing at all
  arrives for the agreed [hold time](../glossary.md#hold-time), the session is
  considered dead.
- [UPDATE](../glossary.md#update) carries the actual routing news: "you can reach
  these prefixes through me, with these properties", or "forget these prefixes"
  (a [withdrawal](../glossary.md#withdrawal)).
- [NOTIFICATION](../glossary.md#notification) reports an error, and the session
  closes right after it.

A route announced in an UPDATE stays valid until it is withdrawn, replaced, or
the session ends. There is no periodic refresh, so a session that is up but
silent is normal.

When the session is between two different ASes it is called
[eBGP](../glossary.md#ebgp-and-ibgp); between two speakers in the same AS it is
iBGP. Some rules differ between the two, and the pages say which.

## How it works

### Bringing a session up

Each side runs a small [finite state machine (FSM)](../glossary.md#finite-state-machine-fsm)
per peer. The six states, in the order a successful session passes through
them:

| State | What is happening |
|---|---|
| Idle | Nothing. Incoming connections from this peer are refused |
| Connect | Waiting for the outgoing TCP connection to complete |
| Active | Listening for, and accepting, a TCP connection from the peer |
| OpenSent | The OPEN has been sent; waiting for the peer's OPEN |
| OpenConfirm | The peer's OPEN was accepted and a KEEPALIVE sent back; waiting for the peer's KEEPALIVE |
| Established | Both sides agreed. UPDATE, KEEPALIVE and NOTIFICATION messages flow |

So the handshake is: TCP connects, each side sends OPEN, each side checks the
other's OPEN and answers with a KEEPALIVE, and on receiving that KEEPALIVE the
session is Established.

If both sides dial each other at the same moment, two TCP connections form. Only
one may survive; the one started by the speaker with the higher BGP Identifier
(a 32-bit number each speaker picks, often written like an IPv4 address) wins.

### What OPEN negotiates

- **AS number.** If it equals the receiver's own AS, the session is internal
  (iBGP); otherwise external (eBGP).
- **Hold time.** Each side proposes a value; both use the smaller. 0 means "no
  keepalives at all"; any other value must be at least 3 seconds.
- **BGP Identifier.**
- **Capabilities.** A list of optional features. A feature is used only if
  *both* sides listed it. The ones ironbgp relies on most:
  - *Multiprotocol* (one entry per address family, e.g. IPv4 unicast, IPv6
    unicast): without it for a family, routes of that family are not exchanged.
    ironbgp discards, and counts, any route, withdrawal or End-of-RIB a peer
    sends for a family the session did not negotiate, and applies the rest of
    the UPDATE ([ADR-057](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).
  - *Four-octet AS numbers*: AS numbers above 65535.
  - *Extended Messages*: messages up to 65,535 octets instead of 4,096.
  - *Graceful Restart*: see [Graceful Restart](graceful-restart.md).

### Keeping it alive

Each side sends a KEEPALIVE often enough that the peer's hold timer never
expires; a third of the hold time is the usual spacing. Any UPDATE also counts as
a sign of life.

### Errors

A speaker that finds an error sends a NOTIFICATION, with an error code and
subcode, and closes the connection. The six error codes are listed under the
precise rules below. Code 6, *Cease*, is also how a session is ended on purpose,
for example when an operator removes a peer.

Errors inside UPDATEs are the exception: since RFC 7606, most malformed
*attributes* no longer tear the session down. The UPDATE is instead treated as
if it had withdrawn the routes it carried ("treat-as-withdraw"), or the bad
attribute is dropped ("attribute discard"). Only errors that make the message
impossible to parse safely still reset the session.

### What an UPDATE carries

One UPDATE has three parts:

1. **Withdrawn routes**: IPv4 prefixes the sender no longer offers.
2. **[Path attributes](../glossary.md#path-attribute)**: properties shared by
   every route announced in this message, for example where the route came from
   ([AS_PATH](../glossary.md#as_path)) and which router to send the traffic to
   ([next hop](../glossary.md#next-hop)).
3. **[NLRI](../glossary.md#nlri)** (Network Layer Reachability Information): the
   IPv4 prefixes being announced with those attributes.

Because all announced prefixes in one UPDATE share one set of attributes, a
speaker sending a large table packs many prefixes with identical attributes into
each message.

IPv6 (and any family other than IPv4 unicast) does not fit in fields 1 and 3.
It travels inside two special attributes instead: **MP_REACH_NLRI** (announce,
with its own next hop) and **MP_UNREACH_NLRI** (withdraw).

The attributes you will meet most often:

| Attribute | Type code | Kind | Meaning |
|---|---|---|---|
| ORIGIN | 1 | Well-known mandatory | How the route entered BGP: IGP, EGP or INCOMPLETE |
| AS_PATH | 2 | Well-known mandatory | The ASes the route has passed through |
| NEXT_HOP | 3 | Well-known mandatory | The IPv4 address to forward traffic to |
| MULTI_EXIT_DISC (MED) | 4 | Optional non-transitive | A hint to a neighbouring AS about which entry point to prefer |
| LOCAL_PREF | 5 | Well-known (iBGP only) | How much this AS prefers the route; higher wins |
| COMMUNITIES | 8 | Optional transitive | Tags; see [Communities](communities.md) |
| MP_REACH_NLRI | 14 | Optional non-transitive | Announcements for other address families, with their next hop |
| MP_UNREACH_NLRI | 15 | Optional non-transitive | Withdrawals for other address families |

"Optional transitive" attributes that a speaker does not understand are still
passed on; "optional non-transitive" ones are dropped.

### In ironbgp

- Peers are configured under `[[peers]]` (`address`, `remote_as`, `port`); the
  daemon's own AS, identifier and proposed hold time are `local_as`, `bgp_id`
  and `hold_time` (default 90) under `[daemon]`. See
  [crates/ironbgpd/README.md, Configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#configuration).
- `ironbgp peer list` shows each peer's FSM state; `ironbgp watch peers`
  streams changes. `ironbgpd check` refuses a `hold_time` of 1 or 2.
- After a session ends or fails, ironbgpd waits `idle_hold_time` (default
  1 s, growing up to `max_idle_hold_time`) before trying again.
- On an eBGP session with no policy configured, nothing is accepted or sent:
  `import_default` and `export_default` default to `reject` for eBGP and
  `accept` for iBGP (RFC 8212, below).
- Which clauses are implemented, and the tests that prove them, are in the
  [ironbgp-session compliance table](../gen/rfc/ironbgp-session.md).

## The precise rules

### Messages and the FSM: RFC 4271

**States.** RFC 4271 §8.2.2 defines Idle ("Initially, the BGP peer FSM is in the
Idle state … BGP FSM refuses all incoming BGP connections for this peer"),
Connect ("waiting for the TCP connection to be completed"), Active ("trying to
acquire a peer by listening for, and accepting, a TCP connection"), OpenSent
("waits for an OPEN message from its peer"), OpenConfirm ("waits for a KEEPALIVE
or NOTIFICATION message") and Established ("can exchange UPDATE, NOTIFICATION,
and KEEPALIVE messages with its peer"). In OpenSent, an OPEN with no errors
(Event 19) makes the speaker send a KEEPALIVE and move to OpenConfirm; in
OpenConfirm, a KEEPALIVE (Event 26) moves it to Established. The section adds
that the FSM "is conceptual" and need only show "the same externally visible
behavior" (§8).

**Internal or external.** §8.2.2, OpenSent: "If the value of the Autonomous
System field is the same as the local Autonomous System number, then the
connection is an "internal" connection; otherwise, it is an "external"
connection."

**Hold time.** §4.2: "a BGP speaker MUST calculate the value of the Hold Timer by
using the smaller of its configured Hold Time and the Hold Time received in the
OPEN message. The Hold Time MUST be either zero or at least three seconds."
§6.5: if no KEEPALIVE, UPDATE or NOTIFICATION arrives within the hold time, "the
NOTIFICATION message with the Hold Timer Expired Error Code is sent and the BGP
connection is closed."

**KEEPALIVE.** §4.4: "A reasonable maximum time between KEEPALIVE messages would
be one third of the Hold Time interval. KEEPALIVE messages MUST NOT be sent more
frequently than one per second." and "If the negotiated Hold Time interval is
zero, then periodic KEEPALIVE messages MUST NOT be sent." A KEEPALIVE is the
19-octet header alone.

**NOTIFICATION.** §4.5: "The BGP connection is closed immediately after it is
sent." Error codes: 1 Message Header Error (§6.1), 2 OPEN Message Error (§6.2),
3 UPDATE Message Error (§6.3), 4 Hold Timer Expired (§6.5), 5 Finite State
Machine Error (§6.6), 6 Cease (§6.7).

**Connection collision.** §6.8: when two connections collide, "one of the
connections MUST be closed", and the convention is "to retain only the
connection initiated by the BGP speaker with the higher-valued BGP Identifier",
comparing identifiers "as 4-octet unsigned integers".

**BGP Identifier (amended by RFC 6286).** RFC 6286 §2.1 redefines it as "a
4-octet, unsigned, non-zero integer that should be unique within an AS". §2.2
makes an OPEN whose identifier "is zero, or … is the same as the BGP Identifier
of the local BGP speaker and the message is from an internal peer" a Bad BGP
Identifier error. §2.3 breaks a collision between equal identifiers (possible
only on an external session): "the connection initiated by the BGP speaker with
the larger AS number is preserved."

### Capabilities: RFC 5492

§3: "a given capability can be used on a peering if that capability has been
advertised by both peers. If either peer has not advertised it, the capability
cannot be used." A speaker receiving a capability it does not recognise "MUST
ignore that capability … the BGP session MUST NOT be terminated in response to
reception of a capability that is not supported by the local speaker."

- **Multiprotocol (RFC 4760 §8):** capability code 1, one per <AFI, SAFI>. "To
  have a bi-directional exchange of routing information for a particular <AFI,
  SAFI> between a pair of BGP speakers, each such speaker MUST advertise to the
  other … the capability to support that particular <AFI, SAFI> route."
- **Four-octet AS (RFC 6793 §3, §9):** capability code 65; it carries the speaker's AS as a
  four-octet value (length 4). Between two speakers that both support it,
  AS_PATH and AGGREGATOR carry four-octet AS numbers. A speaker without a
  two-octet AS number puts the reserved AS_TRANS (23456, §9) in the OPEN's
  "My Autonomous System" field.
- **Extended Messages (RFC 8654 §3–§4):** capability code 6, length 0. "A BGP
  speaker MAY send BGP Extended Messages to a peer only if the BGP Extended
  Message Capability was received from that peer", and an advertiser "MUST be
  capable of receiving a message with a length up to and including 65,535
  octets". OPEN and KEEPALIVE are excluded (§4), and a NOTIFICATION to a peer
  that did not advertise the capability "MUST NOT exceed 4,096 octets" (§5).

### UPDATE: RFC 4271 §4.3 and §5

§4.3: "An UPDATE message is used to advertise feasible routes that share common
path attributes to a peer, or to withdraw multiple unfeasible routes from
service … An UPDATE message MAY simultaneously advertise a feasible route and
withdraw multiple unfeasible routes". "All path attributes contained in a given
UPDATE message apply to all destinations carried in the NLRI field". An UPDATE
"SHOULD NOT include the same address prefix in the WITHDRAWN ROUTES and Network
Layer Reachability Information fields", but if it does the speaker "SHOULD treat
an UPDATE message of this form as though the WITHDRAWN ROUTES do not contain the
address prefix."

§5 sorts attributes into "Well-known mandatory", "Well-known discretionary",
"Optional transitive" and "Optional non-transitive". Mandatory ones "MUST be
included in every UPDATE message that contains NLRI". An unrecognised optional
transitive attribute "SHOULD be accepted" and, if passed on, passed on "with the
Partial bit in the Attribute Flags octet set to 1"; "Unrecognized non-transitive
optional attributes MUST be quietly ignored and not passed along". Type codes
1–7 are defined in §4.3; COMMUNITIES (8) in RFC 1997.

**LOCAL_PREF (§5.1.5).** Included in UPDATEs to internal peers; "A BGP speaker
MUST NOT include this attribute in UPDATE messages it sends to external peers,
except in the case of BGP Confederations", and one received from an external
peer "MUST be ignored" (same exception).

**MULTI_EXIT_DISC (§5.1.4).** "The MULTI_EXIT_DISC attribute received from a
neighboring AS MUST NOT be propagated to other neighboring ASes"; received over
eBGP, it "MAY be propagated over IBGP". ironbgpd sends an eBGP peer the MED of
a route it originates itself, as given to `OriginateRoute`, and no other: a MED
on any learned route is removed, iBGP-learned ones included, since another
router in this AS may have received it from a neighbour. iBGP and confederation
peers are sent the MED unchanged (RFC 5065 §5.2).

**NEXT_HOP (§5.1.3).** To an external peer one hop away, by default "the BGP
speaker SHOULD use the IP address of the interface that the speaker uses to
establish the BGP connection to peer X". Also: "A route originated by a BGP
speaker SHALL NOT be advertised to a peer using an address of that peer as
NEXT_HOP." ironbgpd's handling of the next hop of routes it originates is
ADR-018 in [DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit).

### Other address families: RFC 4760

MP_REACH_NLRI (type 14, §3) and MP_UNREACH_NLRI (type 15, §4) are optional
non-transitive. An UPDATE carrying MP_REACH_NLRI "MUST also carry the ORIGIN and
the AS_PATH attributes", and LOCAL_PREF in iBGP. One whose only NLRI is inside
MP_REACH_NLRI "SHOULD NOT carry the NEXT_HOP attribute", and a receiver "SHOULD
ignore" it if present (§3). The next hop inside MP_REACH_NLRI follows the same
rules as NEXT_HOP (RFC 4271 §5.1.3). RFC 7606 §5.1 adds that MP_REACH_NLRI or
MP_UNREACH_NLRI "SHALL be encoded as the very first path attribute", while a
receiver "MUST still be prepared to receive these fields in any position".
The other attributes follow "in ascending order of attribute type", a SHOULD for
the sender (RFC 4271 §5). ironbgpd's encoder does both, whatever order the
attributes were received in.

### UPDATE errors: RFC 4271 §6.3 as amended by RFC 7606

RFC 7606 §2 defines four approaches, strongest first: session reset, AFI/SAFI
disable, treat-as-withdraw ("treated as though all contained routes had been
withdrawn"), and attribute discard (which "MUST NOT be used except in the case
of an attribute that has no effect on route selection or installation"). §3
amends RFC 4271 §6.3:

- (d) a missing well-known mandatory attribute: "treat-as-withdraw" MUST be used;
- (e) errors in ORIGIN, AS_PATH, NEXT_HOP, MULTI_EXIT_DISC or LOCAL_PREF that
  RFC 4271 answered with a reset now use treat-as-withdraw;
- (f) ATOMIC_AGGREGATE and AGGREGATOR use attribute discard;
- (g) MP_REACH_NLRI or MP_UNREACH_NLRI appearing more than once is a
  NOTIFICATION with "Malformed Attribute List"; any other repeated attribute
  keeps its first occurrence and the rest "SHALL be discarded";
- (j) treat-as-withdraw needs the NLRI and the MP attributes to be parsed; if
  they cannot be, "the "session reset" approach (or the "AFI/SAFI disable"
  approach) MUST be followed".

RFC 4760 §7 says an incorrect MP_REACH_NLRI or MP_UNREACH_NLRI requires deleting
that family's routes from the neighbour, and the speaker "MAY terminate the BGP
session". ironbgpd resets the session in that case: ADR-030 in
[DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-030--an-incorrect-multiprotocol-attribute-resets-the-session).
An unrecognised *well-known* attribute is not amended by RFC 7606 and remains a
session reset under RFC 4271 §6.3.

### Default policy on eBGP: RFC 8212

RFC 8212 §3 adds to RFC 4271 §9.1: "Routes contained in an Adj-RIB-In associated
with an EBGP peer SHALL NOT be considered eligible in the Decision Process if no
explicit Import Policy has been applied", and to §9.1.3: "Routes SHALL NOT be
added to an Adj-RIB-Out associated with an EBGP peer if no explicit Export
Policy has been applied."
