# RPKI and origin validation

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md), and
> the glossary entries for [RPKI](../glossary.md#rpki), [ROA](../glossary.md#roa)
> and [RTR](../glossary.md#rtr).

> **Stub:** this page is an outline; see the PR's stub list.

Anyone can announce any prefix in BGP. [RPKI](../glossary.md#rpki) lets the
holder of an address block publish a signed statement (a
[ROA](../glossary.md#roa)) saying which AS may originate it. A validator checks
those statements and hands the results to routers over the
[RTR](../glossary.md#rtr) protocol; each route is then Valid, Invalid or
NotFound.

## How it works

- Outline: Validated ROA Payloads (prefix, maximum length, origin AS); how the
  origin AS is read from AS_PATH; the three states with a worked example using
  documentation prefixes and ASNs; serial numbers, Serial Notify, and the
  refresh, retry and expire intervals.
- Outline, ironbgpd: `[daemon.rpki]` (`host`, `port`), and `reject_invalid`
  (required, RFC 8481 §5: `true` rejects Invalid routes on import; `false`
  monitors only), `reject_invalid_on_export` (RFC 8893, default `false`:
  validation of the origin a route is sent with, re-judged when the VRPs
  change), fail-open before the first sync, `ironbgp rpki status` and
  `ironbgp rpki validate`. Source:
  [crates/ironbgpd/README.md, RPKI Route Origin Validation](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#rpki-route-origin-validation)
  and the [ironbgp-rpki compliance table](../gen/rfc/ironbgp-rpki.md).

## The precise rules

Already verified against the RFC text, to be expanded:

- RFC 6811 §2: the Route Origin ASN is "the rightmost AS in the final segment of
  the AS_PATH attribute in the Route if that segment is of type AS_SEQUENCE", the
  speaker's own AS for a final confederation segment or an empty AS_PATH, and
  "NONE" otherwise. States: "NotFound: No VRP Covers the Route Prefix", "Valid:
  At least one VRP Matches the Route Prefix", "Invalid: At least one VRP Covers
  the Route Prefix, but no VRP Matches it." An implementation "MUST NOT exclude a
  route from the Adj-RIB-In or from consideration in the decision process as a
  side effect of its validation state, unless explicitly configured to do so."
- RFC 8210 §4: the router sends Serial Query with its current serial, or Reset
  Query to start over; the cache answers with changes and always an End of Data;
  Serial Notify "is only a hint", and the router must poll periodically anyway.
- RFC 8210 §6: Refresh (1–86400 s, recommended 3600), Retry (1–7200 s,
  recommended 600) and Expire (600–172800 s, recommended 7200) intervals; the
  router "MUST NOT retain the data past the time indicated" by Expire.
- To add: RFC 6810 (version 0 fallback), RFC 8210 §5 PDUs and §12 error codes.
