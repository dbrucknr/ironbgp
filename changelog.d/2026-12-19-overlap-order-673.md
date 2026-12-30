## 2026-12-19 (ironbgpd: replacing a block by overlapping routes leaves no gap at the peer — issue #673)

A controller that replaced a /24 by its halves, and withdrew the /24 only after
the halves were accepted, could still have the peer told of the withdrawal
first. Until the halves followed, the peer had no route for addresses that
every table the controller asked for covered. It took a backlog, an initial
table transfer or a Graceful Restart to see it; the final table was always
right, so no test noticed.

Now a withdrawal goes after the overlapping routes that took over before it was
made, and brings them forward with it; so does End-of-RIB, for what a peer
would drop on reading it (RFC 4724 §4.2), and the withdrawal of a route that
has grown too large for an UPDATE. A route that replaces one still unsent
counts from when that one was made. Routes made after the withdrawal never
delay it, and a withdrawal that overlaps nothing unsent goes as before
(ADR-082). The exact promise, and what it leaves out, is in ADR-101 and in the
API documentation; the headroom it needs at a router with a maximum-prefix
limit is in `PERSISTENCE.md`.

Also fixed: a peer that asked for a ROUTE-REFRESH while a route's withdrawal was
pending was not sent the route again if it came back unchanged before that went
(RFC 2918 §4).

The system model now checks after every UPDATE, over random sequences, that no
address is left uncovered (#607), and each part of the rules has a mutant that
a test catches.
