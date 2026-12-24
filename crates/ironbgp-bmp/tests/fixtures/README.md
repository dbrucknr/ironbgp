# BMP captures

## GoBGP

`gobgp-4.12.0.bmp` — the first 80 seconds of a BMP session from GoBGP 4.12.0
(`route-monitoring-policy = "all"`, `statistics-timeout = 15`), monitoring one
eBGP peer (AS 65001, 127.0.0.1) that announced 203.0.113.0/24 (community
65001:7), 198.18.0.0/15 and 2001:db8:1::/48. Recorded with a plain TCP listener;
the bytes are exactly as GoBGP sent them.

The router is AS 65000, router-id 10.0.0.1. It sends pre-policy and
post-policy Adj-RIB-In, and a Loc-RIB Instance Peer whose fabricated OPENs
advertise ADD-PATH Send/Receive for every family and whose UPDATEs carry Path
Identifiers. It sends no End-of-RIB.

## FRR

`frr-10.7.1.bmp` — a whole BMP session from FRR 10.7.1 (`bgpd -M bmp`), image
`quay.io/frrouting/frr:10.7.1`, digest
`sha256:e995beaa50fdc9edb35eadcfefa29b7f062cc06f2b812613789b68fa541554d2`,
8.5 KB. The router (AS 64496, 192.0.2.1) monitors pre-policy, post-policy and
Loc-RIB for IPv4 and IPv6 unicast, with Route Mirroring on, and has two eBGP
neighbors: A (AS 64497, 192.0.2.2) with IPv4 and IPv6 unicast, and B (AS 65550,
2001:db8::3) with IPv6 unicast. The bytes are exactly as FRR sent them.

`frr-10.7.1.json` — for each step of the recording, how many bytes FRR had sent
by its end, and FRR's own tables then, from `vtysh ... json`. These are the
expected values of `interop_frr.rs`. The steps: initial dump, announce,
withdraw, one round of Statistics Reports, B closes its session, B returns, the
router closes A's session.

To record both again (about a minute, needs only Docker), run the command at the
top of `record_frr.py`. For another FRR release, change the image there, `OUT`,
and the names in `interop_frr.rs`.

What FRR 10.7.1 does that a station should know, each pinned by a test:

| FRR | The RFCs | At the station |
|---|---|---|
| Sends no withdrawal when a neighbor withdraws a route that import policy had rejected | RFC 7854 §5: "When a route is withdrawn by a peer, a corresponding withdraw is sent" | The route stays in the pre-policy view until the Peer Down |
| Sends no Loc-RIB withdrawal for the routes of a neighbor whose session ended | RFC 9069 §5.4: Route Monitoring conveys "incremental Loc-RIB changes" | The routes stay in the Loc-RIB view. Fixed after 10.7.1 ([FRR #23532](https://github.com/FRRouting/frr/pull/23532)) |
| Sends no End-of-RIB for a neighbor that comes up after the initial dump | RFC 7854 §5: "When the initial dump is completed for a given peer, this MUST be indicated" | `end_of_rib_received` stays false for it |
| Gives reason 2, FSM event 0, when the router itself shuts a neighbor down | RFC 7854 §4.9: reason 1 with the NOTIFICATION | Reported as sent |
| Puts the inner NOTIFICATION of a Hard Reset in the Peer Down | RFC 7854 §4.9: "as received from the peer" | Reported as sent; Route Mirroring has the original |
| Counts only the routes it originated in the Loc-RIB peer's gauge 8 | RFC 9069 §5.6: "Number of routes in Loc-RIB" | Reported as sent |
| Leaves `LOCAL_PREF` out of post-policy and Loc-RIB routes | No clause requires it | The route has no `LOCAL_PREF` |
| Sends a route it originated twice, once with the L bit set on the Loc-RIB peer | RFC 9069 §4.2: unused bits are sent as 0 and ignored on receipt | One route in the Loc-RIB view |
| Sends one Loc-RIB End-of-RIB per neighbor with the family | One is enough | Harmless. With no such neighbor there would be none; fixed after 10.7.1 ([FRR #23819](https://github.com/FRRouting/frr/pull/23819)) |
