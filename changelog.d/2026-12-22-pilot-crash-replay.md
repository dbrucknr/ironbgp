## 2026-12-22 (docs: the pilot uses crash replay, under two conditions)

The pilot page now sets `forwarding_state_after_crash = "replay"`, an owner
decision of 2026-12-21; the default stays off. It names the two conditions,
both a go/no-go box: the router's stale-route timer is finite and a recovery
measured at peak fits inside it, and the controller orders its replay against
live changes.
