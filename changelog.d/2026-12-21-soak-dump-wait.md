## 2026-12-21 (lab soak: read the router's table only once it is written)

The soak compared the router's table with the controller's list as soon as
FRR's `dump bgp routes-mrt` command returned. bgpd writes the dump later, from
an event of its own, so at a million routes the soak read a file that ended
early on a whole record and reported most routes missing while the router held
them all. The soak now waits until no process in the router's container holds
the file open, seen twice a second apart, within the same 300 s.
