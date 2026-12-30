## 2026-12-21 (lab soak: read the router's table only once it is written)

The soak compared the router's table with the controller's list as soon as
FRR's `dump bgp routes-mrt` command returned. bgpd writes the dump later, from
an event of its own, so at a million routes the soak read a file that ended
early on a whole record and reported most routes missing while the router held
them all. The soak now waits until no process in the router's container holds
the file open, seen twice a second apart, within the same 300 s.

The address held blocked for the whole run is now unblocked right after the
final checkpoint, and the whole table is withdrawn only after that has settled.
Sent after the withdrawal of the whole table, which is no phase of its own,
the unblock waited behind it at the router and was still judged at rest: 8.6 s
at a million routes, against a 2 s limit.
