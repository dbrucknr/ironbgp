## 2026-12-29 (docs: Labs 3, 4 and 6 run for real, and a new Lab 7, "Under attack")

Labs 3, 4 and 6 were predictions; they have now been run end to end and
corrected. The largest corrections: `containerlab stop` takes the link away
before ironbgpd can say goodbye, so Lab 3 stops with `docker stop` and shows
FRR keeping the route as stale; Lab 4's table was too small to see the queue;
in Lab 6 a refused configuration makes the container restart, not exit.

Lab 7 blocks an address while a slow router is still taking 400,000 routes,
with an ordinary and an urgent change, then resets the session.

The kernel can hold more than 64 KiB of unsent data for a session, since the
last write can pass `TCP_NOTSENT_LOWAT`; the flow model and chapter 5 now say
so.
