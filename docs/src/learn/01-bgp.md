# 1. BGP in one sitting

> **You'll need to know:** nothing about networking.
> [What pathvector does, in plain language](../start/index.md) is a useful
> five-minute warm-up, and every unfamiliar word links to the
> [glossary](../glossary.md).

**TL;DR**

- The internet is many separately run networks; BGP is how they tell each other which addresses they can reach.
- Two BGP speakers hold a long-lived conversation (a session) and exchange UPDATE messages: "to reach these addresses, go via me".
- Each route carries path attributes (where it came from, who to send traffic to, how preferred it is), and pathvector models every one as a Rust type.

**What you'll be able to do after this**

- Explain what problem BGP solves, using the words AS, prefix, route, session and UPDATE correctly.
- Name the common path attributes and say what each is for.
- Find where pathvector represents an UPDATE and its attributes in the code.

## The picture: road signs

Imagine a country with no central map. Each town only knows its own streets,
and at every junction there are signs: "to reach Northtown, go this way". Every
town puts up signs for the places it can reach, and copies useful signs from
its neighbours, adding its own name to them: "to reach Northtown, go via
Easttown, then Midtown".

That is BGP. A town is a network, a sign is a route, and the message that puts
a sign up (or takes it down) is an UPDATE.

```text
   AS 64497 (a router)                       AS 64496 (pathvectord)
  ┌─────────────────────┐   one session    ┌────────────────────────┐
  │                     │ ◀═══════════════ │                        │
  │  reads the signs,   │    UPDATE:       │  puts up a sign:       │
  │  picks the best,    │  "198.51.100.0/24│  "to reach             │
  │  forwards traffic   │   via 192.0.2.1, │   198.51.100.0/24,     │
  │                     │   path: 64496"   │   go via me"           │
  └─────────────────────┘                  └────────────────────────┘
            later, a withdrawal: "take the 198.51.100.0/24 sign down"
```

## The problem BGP solves

The internet is not one network. It is tens of thousands of independently run
networks, each called an [Autonomous System (AS)](../glossary.md#autonomous-system-as):
a network under one administration with one routing policy, identified by a
number. This course uses AS 64496 and AS 64497, numbers reserved for
documentation (RFC 5398).

Each AS owns or serves blocks of addresses. A block is a
[prefix](../glossary.md#prefix), written as an address and a length:
`198.51.100.0/24` is the 256 addresses that share their first 24 bits. A
[route](../glossary.md#route) says "for addresses in this prefix, send packets
to this neighbour". The neighbour's address is the
[next hop](../glossary.md#next-hop).

Nobody can configure every route by hand, and nobody is in charge of a central
list. [BGP](../glossary.md#bgp), the Border Gateway Protocol (version 4,
[RFC 4271](https://www.rfc-editor.org/rfc/rfc4271)), lets each AS announce
what it can reach and learn what its neighbours can reach. Each AS then
decides, by its own policy, which of the routes it hears to use and which to
pass on.

Two things make BGP different from the routing protocols used *inside* a
network:

- **It carries policy, not just distance.** An AS may prefer a route because a
  customer pays for it, not because it is shorter. Attributes such as
  LOCAL_PREF (below) exist to express that.
- **It is incremental.** A speaker sends its whole table once when a session
  starts, then only changes. There is no periodic resend, so a quiet session
  is a healthy one ([Sessions and UPDATEs](../bgp/sessions-and-updates.md)).

## Sessions: who talks to whom

A [session](../glossary.md#session) is one long-lived TCP connection between
two BGP speakers, on port 179. A [peer](../glossary.md#peer) is the speaker at
the other end. Unlike a web request, the connection stays open for days or
months, and everything the two sides know about each other's routes lives only
as long as it does: when it closes, each side forgets the other's routes
(RFC 4271 §3.1), unless they agreed in advance to keep them for a while
([Graceful Restart](../glossary.md#graceful-restart), chapter 7).

When the two speakers are in different ASes the session is
[eBGP](../glossary.md#ebgp-and-ibgp) (external); in the same AS it is iBGP
(internal). Several rules differ between them, and this course says which.

A session uses five message types, defined in
`crates/pathvector-session/src/message/header.rs`, `enum MessageType`:

| Type | Name | Purpose |
|---|---|---|
| 1 | [OPEN](../glossary.md#open) | Introduce yourself: AS number, identifier, proposed timers, optional features |
| 2 | [UPDATE](../glossary.md#update) | Put signs up, take signs down |
| 3 | [NOTIFICATION](../glossary.md#notification) | Report an error and hang up |
| 4 | [KEEPALIVE](../glossary.md#keepalive) | "Still here" |
| 5 | ROUTE-REFRESH | "Please send me your routes again" (RFC 2918) |

Every message starts with the same 19-byte header: 16 bytes of `0xFF`, a
2-byte length and a 1-byte type (RFC 4271 §4.1; `MARKER` and `HEADER_LEN` in
[header.rs](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/message/header.rs)).
A message is at most 4,096 bytes (`MAX_LEN`), or 65,535 (`MAX_LEN_EXTENDED`)
for messages other than OPEN and KEEPALIVE sent to a receiver that advertised
Extended Messages (RFC 8654; `Capability::ExtendedMessage`). Chapter 2 is the
whole story of a session; for now, a session is the phone line the signs
travel over.

## UPDATE: putting signs up and taking them down

An UPDATE has three parts (RFC 4271 §4.3):

1. **Withdrawn routes**: prefixes the sender no longer offers. This is a
   [withdrawal](../glossary.md#withdrawal): the sign comes down.
2. **[Path attributes](../glossary.md#path-attribute)**: properties shared by
   every route this message announces.
3. **[NLRI](../glossary.md#nlri)** (Network Layer Reachability Information):
   the prefixes being announced with those attributes.

pathvector decodes this into `UpdateMessage` in
[`crates/pathvector-session/src/message/update.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/message/update.rs),
with three fields that match the wire layout: `withdrawn`, `attributes` and
`announced`.

Those two prefix lists only hold IPv4 unicast routes; the 1994-era format had
no room for anything else. IPv6 (and every other address family) travels
inside two attributes instead, `MP_REACH_NLRI` and `MP_UNREACH_NLRI`
(RFC 4760). So "this UPDATE announces nothing" is not the same as "the
`announced` field is empty": an IPv6 announcement has an empty `announced` and
an `MP_REACH_NLRI` attribute.

Two facts about UPDATEs are easy to miss:

- **One set of attributes per message.** Every prefix announced in one
  UPDATE shares one attribute set, so a speaker packs prefixes with identical
  attributes together. Chapter 5 shows pathvector doing that.
- **A new announcement replaces the old one.** Announcing a prefix the
  sender already announced replaces the earlier route; there is no separate
  "modify". RFC 4271 §3.1 lists "a replacement route with the same NLRI" as
  one of the three ways to withdraw a route, and §9 says the new route
  replaces the old one, "thus implicitly withdrawing the older route from
  service".

## Path attributes: what is written on the sign

`enum PathAttribute` in
[update.rs](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/message/update.rs)
lists every attribute pathvector decodes, each with its type code. The value
types it uses live in the `pathvector-types` crate. The attributes you will
meet in this course:

| Attribute (code) | What it says | pathvector type |
|---|---|---|
| ORIGIN (1) | How the route entered BGP: IGP, EGP or INCOMPLETE | `enum Origin` in [`crates/pathvector-types/src/attr.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-types/src/attr.rs) |
| [AS_PATH](../glossary.md#as_path) (2) | The ASes the route has passed through, nearest first | `struct AsPath` in [`crates/pathvector-types/src/aspath.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-types/src/aspath.rs) |
| NEXT_HOP (3) | The IPv4 address to send traffic to | `PathAttribute::NextHop(Ipv4Addr)`; the IPv4/IPv6 `enum NextHop` in `attr.rs` |
| MULTI_EXIT_DISC, or [MED](../glossary.md#med) (4) | A hint to a neighbouring AS about which of several links into this AS to prefer; lower wins | `struct Med` in `attr.rs` |
| [LOCAL_PREF](../glossary.md#local_pref) (5) | How much *this* AS prefers the route; higher wins. Only exchanged inside an AS | `struct LocalPref` in `attr.rs` |
| [COMMUNITIES](../glossary.md#community) (8) | Sticky labels, 32 bits each, often written `64496:100` (RFC 1997) | `struct Community` in [`crates/pathvector-types/src/community.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-types/src/community.rs) |
| MP_REACH_NLRI (14) / MP_UNREACH_NLRI (15) | Announcements and withdrawals for IPv6 and other families, with their own next hop | `MpReachNlri`, `MpUnreachNlri` in `update.rs` |

A few of these deserve one more sentence each, because later chapters lean on
them.

**AS_PATH is the loop detector.** Each time a route crosses into another AS,
the sender adds its own AS number to the front. pathvector does this in
`fn prepare_outbound` in
[`crates/pathvector-rib/src/outbound.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/src/outbound.rs)
(`prepend(Asn::new(public_as))` for an external peer). A speaker that finds
its own AS in a received path knows the route has looped. pathvector checks
that in `fn check_as_path` on `IngressGate` in
[`crates/pathvectord/src/daemon/ingress.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/ingress.rs):
such a route is kept in the peer's inbox but is not eligible to be chosen
(`IngressDrop::AsLoop`, disposition `Ineligible`, RFC 4271 §9.1.2). The length
of the path is also an early rung on the best-path ladder (chapter 4).

**LOCAL_PREF never crosses an AS boundary.** RFC 4271 §5.1.5: "A BGP speaker
MUST NOT include this attribute in UPDATE messages it sends to external peers"
(confederations are the one exception), and `prepare_outbound` sets `route.local_pref = None`
for `PeerType::External`.

**Communities are labels, not instructions.** A community means whatever the
receiving network has agreed it means. A few are well known:
`Community::NO_EXPORT` ("don't pass this on outside your AS",
`0xFFFFFF01`), `NO_ADVERTISE` ("don't pass this on to anyone") and
`BLACKHOLE` (`0xFFFF029A`, "discard traffic to this prefix", RFC 7999). The
type only names them; the export rules live in
`pathvector_rib::outbound::is_export_suppressed`, as the doc comment on
`struct Community` says. [Communities and BLACKHOLE](../bgp/communities.md)
covers the rules.

**Unknown attributes are kept, not dropped, when they are transitive.** An
attribute marked *optional transitive* that a speaker does not understand is
still passed on; *optional non-transitive* ones are dropped (RFC 4271 §5).
pathvector keeps the raw bytes of an unrecognised optional transitive
attribute in `struct UnknownAttribute` (`attr.rs`); its doc comment notes that
it is never built for a non-transitive one.

## Malformed input, briefly

What happens when an UPDATE is broken? The original rule (RFC 4271 §6.3) was
"send a NOTIFICATION and close the session", which throws away every route on
it. RFC 7606 revised that: most attribute errors now make the receiver treat
the UPDATE's routes as withdrawn ("treat-as-withdraw") or drop the one bad
attribute, and keep the session up. pathvector applies that revision in the
session's state machine, `FsmInput::MalformedUpdate` in
[`crates/pathvector-session/src/fsm/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-session/src/fsm/mod.rs),
and only once the session is Established. Chapter 3 follows a received route
in detail.

## Exercises

### Exercise 1: read the labels

Run the documentation examples for the community type:

```console
$ cargo test -p pathvector-types --doc Community
```

**Predict first:** the example on `struct Community` builds
`Community::from_parts(65000, 100)`. What do `high()`, `low()` and
`to_string()` return? Is `NO_EXPORT` "well known"?

<details>
<summary>Answer</summary>

`high()` is 65000, `low()` is 100, and the string is `"65000:100"`: a standard
community is one 32-bit number, written as two 16-bit halves. The example also
asserts `Community::NO_EXPORT.is_well_known()`: the well-known values are in
the reserved range `0xFFFF0000`–`0xFFFFFFFF` (RFC 1997). The run ends with
`test result: ok. 16 passed` (every doc test in `community.rs` whose name
contains `Community`).

</details>

### Exercise 2: a sign crosses a border

Read `fn prepare_outbound` in
[`crates/pathvector-rib/src/outbound.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvector-rib/src/outbound.rs).

**Predict:** pathvectord in AS 64496 (no confederation) originates
`198.51.100.0/24` with an empty AS_PATH and a LOCAL_PREF of 200, and exports
it to an external peer in AS 64497. What AS_PATH and LOCAL_PREF does the peer
receive?

<details>
<summary>Answer</summary>

AS_PATH `64496`: the `PeerType::External` arm strips confederation segments,
then prepends `public_as`, which equals the local AS when no confederation is
configured. LOCAL_PREF is not sent at all: the same arm sets
`route.local_pref = None`, following RFC 4271 §5.1.5. The next hop is also
rewritten to the daemon's own address unless the route already had one the
treatment keeps (`keeps_next_hop`).

</details>

### Exercise 3: spot the loop

Read `fn check_as_path` and `fn disposition` on `IngressDrop` in
[`crates/pathvectord/src/daemon/ingress.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/ingress.rs).

**Predict:** pathvectord is AS 64496. A peer announces a route whose AS_PATH
is `64497 64496`. Is it dropped, withdrawn, or kept? What if the path were
`64497 0 64496`? Then run the unit test that checks the first case:

```console
$ cargo test -p pathvectord --bin pathvectord local_as_and_confederation_id_are_loops
```

<details>
<summary>Answer</summary>

`64497 64496` contains the local AS, so `check_as_path` returns
`IngressDrop::AsLoop`, whose disposition is `Ineligible`: the route replaces
the peer's previous route for that prefix in the peer's Adj-RIB-In, but it is
never a candidate for best path (RFC 4271 §9.1.2). With AS 0 in the path the
verdict is `AsZero`, checked first, whose disposition is `TreatAsWithdraw`
(RFC 7607 §2 and RFC 7606): the route is removed outright. The test prints
`test result: ok. 1 passed`. (`pathvectord` is a binary crate, so its unit
tests run with `--bin pathvectord`, not `--lib`.)

</details>

## You've got it if you can…

- Explain, without notes, why "the session closed" means "both sides forgot
  each other's routes", and name the feature that changes that.
- Name the three parts of an UPDATE and say where IPv6 routes go instead.
- Say which attribute detects loops, which never leaves the AS, and where in
  pathvector each rule is enforced.

## Go deeper

- [BGP for pathvector operators](../bgp/index.md) and
  [Sessions and UPDATEs](../bgp/sessions-and-updates.md): the same ground,
  with the precise RFC rules.
- [Communities and BLACKHOLE](../bgp/communities.md).
- [Crate map](../how/crates.md): where `pathvector-types` and
  `pathvector-session` sit.
- RFC 4271 §4 (messages), §5 (attributes); RFC 4760 (multiprotocol); RFC 7606
  (error handling).
