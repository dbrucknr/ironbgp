## 2026-12-24 (ironbgp-lab: the soak sends single changes as single changes, and waits for the router — part of issue #286)

The first hour at 2.9M routes failed two verdicts for reasons of the soak's
own. It sent each single block or unblock as a batch of one route, and
ironbgpd puts only `OriginateRoute` and `WithdrawOriginatedRoute` ahead of a
batch's backlog (ADR-082), so it judged how long a change waits behind the
load: p99 1,141 ms. It now uses those calls. It also took the router to be at
rest 5 s after a load; FRR was still working through the routes it had
received. The changes judged at rest now begin once the router has applied a
block sent behind the load. No limit changed.

Tests: which call a change goes by; a run without the block behind the load, or
without one at rest, is not a pass; runs at 2.9M routes before and after.
