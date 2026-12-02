# BMP captures

`gobgp-4.12.0.bmp` — the first 80 seconds of a BMP session from GoBGP 4.12.0
(`route-monitoring-policy = "all"`, `statistics-timeout = 15`), monitoring one
eBGP peer (AS 65001, 127.0.0.1) that announced 203.0.113.0/24 (community
65001:7), 198.18.0.0/15 and 2001:db8:1::/48. Recorded with a plain TCP listener;
the bytes are exactly as GoBGP sent them.

The router is AS 65000, router-id 10.0.0.1. It sends pre-policy and
post-policy Adj-RIB-In, and a Loc-RIB Instance Peer whose fabricated OPENs
advertise ADD-PATH Send/Receive for every family and whose UPDATEs carry Path
Identifiers. It sends no End-of-RIB.
