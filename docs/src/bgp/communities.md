# Communities and BLACKHOLE

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md), and
> the glossary entries for [community](../glossary.md#community) and
> [BLACKHOLE](../glossary.md#blackhole).

> **Stub:** this page is an outline; see the PR's stub list.

A [community](../glossary.md#community) is a tag attached to a route. Networks
agree among themselves what their tags mean, for example "don't pass this on" or
"drop traffic to this address". A few tags have the same meaning everywhere.
[BLACKHOLE](../glossary.md#blackhole) is one of them: it asks the receiving
network to throw away traffic to that prefix, usually to absorb an attack.

## How it works

- Outline: the `AS:value` notation (e.g. `64496:666`); the well-known
  NO_EXPORT, NO_ADVERTISE and NO_EXPORT_SUBCONFED; large communities
  (`64496:1:2`); attaching communities to an originated route with
  `pathvector route originate … --community 64496:666`.
- Outline: BLACKHOLE needs an agreement per session and an authorised prefix;
  pathvectord's `blackhole_authorized_prefixes` is that agreement, and an honoured
  request becomes a kernel null route and is never exported. Source:
  [crates/pathvectord/README.md, BLACKHOLE routes (RFC 7999)](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md#blackhole-routes-rfc-7999)
  and the [pathvectord compliance table](../gen/rfc/pathvectord.md).

## The precise rules

Already verified against the RFC text, to be expanded:

- RFC 1997: COMMUNITIES is "an optional transitive attribute of variable length"
  of four-octet values, type code 8. Values 0x00000000–0x0000FFFF and
  0xFFFF0000–0xFFFFFFFF are reserved; the rest carry "an autonomous system number
  in the first two octets". NO_EXPORT (0xFFFFFF01): "MUST NOT be advertised
  outside a BGP confederation boundary"; NO_ADVERTISE (0xFFFFFF02): "MUST NOT be
  advertised to other BGP peers"; NO_EXPORT_SUBCONFED (0xFFFFFF03): "MUST NOT be
  advertised to external BGP peers".
- RFC 7999 §5: BLACKHOLE is 0xFFFF029A (65535:666). §3.1: "In a bilateral peering
  relationship, use of the BLACKHOLE community MUST be agreed upon by the two
  networks before advertising it", and it "SHOULD be ignored, if it is received
  by a network that it not using it". §3.2: a receiver "SHOULD add the
  NO_ADVERTISE or NO_EXPORT community". §3.3: honour it only if "The announced
  prefix is covered by an equal or shorter prefix that the neighboring network
  is authorized to advertise" and "The receiving party agreed to honor the
  BLACKHOLE community on the particular BGP session"; origin validation must not
  "inadvertently block legitimate announcements carrying the BLACKHOLE
  community". §4: without explicit configuration, network elements "SHOULD NOT
  discard traffic".
- RFC 8092 §3: a large community is 12 octets (Global Administrator, Local Data
  Part 1, Local Data Part 2); "Duplicate BGP Large Community values MUST NOT be
  transmitted" and a receiver "MUST silently remove" them. §5: canonical form
  `64496:4294967295:2`. §6: a length that is not "a non-zero multiple of 12" is
  malformed and handled with treat-as-withdraw.
- To add: RFC 4360 extended communities.
