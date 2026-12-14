## 2026-12-14 (ironbgpd: the MRAI gate looks a destination up once and copies no route — issue #509)

For an eBGP peer, `MraiTracker::gate` used to look every destination up in the
peer's MRAI stamps before the Adj-RIB-Out diff and, inside the 30-second
interval, copy the route the peer held, whatever the diff then decided; an
announcement looked the destination up a second time to stamp it. The diff now
returns the route its announcement replaced, which is what a held announcement
puts back, so the gate reads nothing of the Adj-RIB-Out and looks the
destination up once, only for an announcement or a withdrawal. Behaviour is
unchanged: a property test runs random originations, withdrawals and interval
expiries through the new gate and the old one and compares what is sent, what
the Adj-RIB-Out holds and what is held back. A counted-cost test bounds the
lookups at one per changed destination and the copies at none, with the old
gate as its negative control. On a 300,000-route origination and withdrawal to
one eBGP peer the daemon runs about 2% fewer instructions (about 740 per
route).
