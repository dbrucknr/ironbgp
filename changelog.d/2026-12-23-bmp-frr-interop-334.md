## 2026-12-23 (ironbgp-bmp: tested against FRR — issue #334)

The BMP station had met only GoBGP. It is now tested with a session recorded from FRR 10.7.1
(`bgpd -M bmp`): pre- and post-policy Adj-RIB-In, the Loc-RIB (RFC 9069), End-of-RIB, an announcement,
a withdrawal, Statistics Reports, Route Mirroring, and Peer Down from either side. After each step the
station's views are compared with FRR's own tables, read with `vtysh` when the session was recorded.

- The station read everything FRR sent correctly, so nothing in it changed.
- FRR 10.7.1 leaves some routes in a station's view: it sends no withdrawal for a route its import
  policy had rejected (RFC 7854 §5), nor for the Loc-RIB routes of a neighbor whose session ended (RFC
  9069 §5.4; fixed upstream after 10.7.1). These and its smaller departures are listed in
  `crates/ironbgp-bmp/tests/fixtures/README.md`.
- Negative controls: a lost withdrawal, a wrong policy flag and a lost End-of-RIB in the recording are
  each caught.

`tests/fixtures/record_frr.py` records the session again, inside FRR's own image. BIRD 3.4.1 can send
BMP too, for pre- and post-policy Adj-RIB-In only; it is not tested.
