## 2026-12-14 (ironbgpd: the MRAI gate looks a destination up once and copies no route — issue #509)

For a peer with an MRAI interval, `MraiTracker::gate` (now in
`daemon/mrai.rs`) used to do the following for every
destination:

- look it up in the peer's MRAI stamps before the Adj-RIB-Out diff;
- inside the peer's interval, copy the route the peer held, whatever the
  diff then decided;
- for an announcement, look it up twice more to stamp it (`insert` searches
  before it stores).

The diff now returns the route its announcement replaced. That is what a held
announcement puts back, so the gate no longer reads the Adj-RIB-Out. It
searches the stamps once, and only for an announcement or a withdrawal. A new
destination is stored where that search found nothing, using
`GrowingMap::insert_absent`, new in ironbgp-rib.

Behaviour is unchanged. A property test runs random originations, withdrawals
and interval expiries through the new gate and the old one. It compares what
is sent, what the Adj-RIB-Out holds and what is held back.

A counted-cost test counts every search the stamp map makes. It bounds them at
one per changed destination, with no route copies. The old gate is its negative
control.

On a 300,000-route origination and withdrawal to one eBGP peer, the daemon runs
about 2% fewer instructions, about 740 per route.
