## 2026-12-23 (ironbgpd: the system model measures time and blocks — issue #607)

Tests only. The system model ended every MRAI interval with an event, had no
BLACKHOLE policy, and could not repeat every failure.

- It now runs on a paused clock. Between events it checks that a change held
  back by `advertisement_interval` goes neither before its interval ends nor
  after (RFC 4271 §9.2.1.1), and that every peer otherwise holds its table as
  soon as the daemon has nothing left to do.
- Routes can carry BLACKHOLE. At every UPDATE, removing a block may not unblock
  an address that another block still covers. The one exception is a block that
  the interval itself holds back, and a test pins when it starts and ends.
- Peers send BLACKHOLE requests, with and without an agreement (RFC 7999 §3.3).
  The model checks the null routes after every event.
- A case is now the same run every time. Before, the order of the daemon's hash
  maps changed some runs, so a saved seed might not fail again.

Each new check has a negative control.
