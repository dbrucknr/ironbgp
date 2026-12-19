## 2026-12-18 (docs: one page to set up Graceful Restart)

With the defaults a router drops every originated route when `ironbgpd` stops
or crashes, and what to set to prevent that was spread over seven documents,
none of which named a router's setting. `docs/src/deploy/graceful-restart.md`
is now the one place for it: what to set on `ironbgpd` and on Junos, IOS-XR
and FRR, the time budget, how to verify and rehearse it, and symptoms. The
operator's guide, the configuration page, the `ironbgpd` README,
`PERSISTENCE.md`, the pilot runbook and the origination profile link to it
instead of repeating it.

Corrected: the operator's guide's example said the router keeps our routes
"while this daemon restarts" but set `shutdown_mode = "withdraw"`, which makes
it drop them; it now sets `"retain"` and `forwarding_state_after_crash =
"replay"`. Statements that FRR and vendor routers had never been run, that the
store's #501 was open, and that a changed route can wait 45 s (#512) were out
of date. The new page's example is in the test that loads every documented
configuration.
