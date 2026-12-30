## 2026-12-18 (ironbgp-session: a write that fails on an adopted collision candidate ends the attempt — issue #643)

When a session carried on over a second connection from its peer (RFC 4271 §6.8, RFC 4724 §5)
and our OPEN or KEEPALIVE could not be written on it, the connection was dropped but the state
machine was not told. The session stayed in OpenConfirm with no connection until the hold time
ran out. With a hold time of 0 it stayed there for good, and refused the peer's own attempts
to connect, until an operator restarted it.

The failure now takes the session to Idle (RFC 4271 §8.2.2 OpenConfirm, Event 18), and it
dials again after `idle_hold_time`, as after any other failure there. `connection to the peer
failed` gives that as the next attempt, where it said `not scheduled`.

A write error in an Established session is now logged at WARN with the operating system's
error, as a read error was. `session down reason="unclean"` alone did not say why.

Tests drive a failed OPEN and a failed KEEPALIVE on an adopted connection, each with a hold
time of 90 s and of 0, on a paused clock.
