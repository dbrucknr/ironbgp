## 2026-12-23 (ironbgp-lab: `speaker-outage` no longer announces a removed prefix again before the router is read)

`speaker-outage --graceful-restart` failed `judge.latency.session_end` in both
families on every run at the default size. The fault was the scenario's, not
ironbgpd's. While the speaker is down the controller withdraws the table's last
two routes per family; the router keeps them stale and removes them at the next
session's End-of-RIB (RFC 4724 §4.2). About two seconds later the scenario's
churn announced one of the two again as its "new" prefix, so the table read at
the end could not show that the route had left, and the judge said so
("unconfirmed"). It had gone unnoticed while such a removal was judged against
the 10 s withdrawal limit, which the announcement beat; since #703's change the
removal is due at End-of-RIB, and the announcement comes after it.

The churn after an outage now stays clear of the removed prefixes and announces
one the table never held, in `speaker-outage`, `outage-reconcile` and
`host-loss`. `host-loss` had been given a fix for this already, but one that
still touched the removed prefixes with tables under about 100 routes. The
verdict is unchanged. Tests:
`churn_after_an_outage_leaves_the_outages_removals_alone` and
`a_removal_left_to_end_of_rib_needs_the_final_read`.
