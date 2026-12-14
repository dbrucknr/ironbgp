## 2026-12-14 (ironbgpd: no OTC naming a configured confederation member leaves the confederation — issue #527)

RFC 9234 §5: "on egress from the AS Confederation, an UPDATE MUST NOT contain an OTC
Attribute with a value corresponding to any Member-AS Number other than the AS
Confederation Identifier", and "Once the OTC Attribute has been set, it MUST be
preserved unchanged (this also applies to an AS Confederation)". The egress check
(`outbound::member_as_otc`) recognised only our own Member-AS Number and those in the
selected route's `AS_CONFED_*` segments. A route whose OTC named a member that the
configuration lists (a peer with `confederation_member = true`) but that the route's
path does not, such as one an external source marked with it, was sent to external
peers with that OTC, in both families.

The check now also takes the Member-AS Numbers of the configured member peers
(`RibSnapshot::confederation_members`, from the configuration file and `AddPeer`). The
route is withheld, as the OTC may not be changed, and counted and logged like the
other Member-AS refusals (`ironbgpd_bgp_otc_egress_blocked_total{reason="member_as"}`).
Every send path (UPDATE, initial dump, ROUTE-REFRESH, re-evaluation walk) goes through
the same check, and adding or removing a member peer that changes the set re-evaluates
every peer's exports, so routes sent before the member was added are withdrawn. A
member neither configured nor on the route's path is still unknown to the daemon.
Tests in `daemon/tests/otc_confederation.rs`, including a property test over the
configured members, the route's source and path, and the OTC value, and the negative
control `ConfiguredMembersIgnored`.
