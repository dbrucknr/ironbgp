## 2026-12-24 (ironbgpd: a batch's route lines no longer push other log lines out — ADR-094)

With the per-route log lines on (`ironbgpd::route=debug`), a large batch kept the INFO, DEBUG and
TRACE share of the log queue full while it logged. Its own lines wait for room; any other line of
those levels was dropped, even with a log reader that kept up, "ironbgpd stopped" included. The
loss was counted and reported, as designed. Lines that wait now fill at most half of the share.
