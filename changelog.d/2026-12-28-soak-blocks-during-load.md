## 2026-12-28 (ironbgp-lab: the soak times blocks made during a load — part of issues #286 and #789)

The origination soak measured when a change reached the router during a full
load, but a block's effect on traffic only after the load or at rest. Now eight
probe addresses of their own are blocked one by one while each load is being
sent. `soak.blocking` reports how soon each stopped traffic, apart for the first
load, whose routes are all new to the router. There is no limit on that time,
much of which is the router's; a block that has no effect before it is ended,
or that leaks afterwards, fails.

The soak's catalogue version is now 2. A run made before this is judged as it
was.

Tests: a slow block passes and is reported; one that leaks, one without effect
and one never sent each fail; a run without such blocks is judged without them.
