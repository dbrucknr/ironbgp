## 2026-12-23 (ironbgp-rib: best-path selection no longer prefers the older eBGP route — issue #73)

**Behaviour change.** Between two eBGP routes equal through interior cost, the one
with the lower BGP Identifier now wins, as RFC 4271 §9.1.2.2 says, whichever came
first. ironbgp used to prefer the older one. That is not an RFC 4271 step, nor what
RFC 5004 describes (keep the *current* best): a best route announced again, now equal
to an older one, lost to it. The best path of prefixes decided by age changes with
the upgrade, and a new equal route with a lower identifier now replaces the best
path. See ADR-108.
