## 2026-12-19 (ironbgpd: `check` warns about Graceful Restart settings that lose routes)

Some configurations were accepted without a word although the router would drop
every originated route. `ironbgpd check` and every start now warn, with what
will happen and the setting to change. Nothing that was accepted is refused, and
no default changes:

- `shutdown_mode = "withdraw"` (the default) with `graceful_restart_time > 0`
  and `fib_install = false`: every planned stop drops the routes.
- No Forwarding State setting with `graceful_restart_time > 0`, on a speaker
  that only originates: they go when the session returns.
- `graceful_restart_time = 0` on a speaker that only originates: they go at any
  stop, crash or session loss.
- `idle_hold_time` + `connect_retry_time` of a peer not under the Restart Time
  (the default 120 s against 120 s): after one failed dial the next is too late.
  `AddPeer` logs this one too.
- `replay_timeout` so long that one failed dial after it is too late.

"Only originates" means `fib_install = false`, no peer with an `import_default`
of `accept` (in effect), and at least one with an `export_default` of `accept`.

The WARN at session up for a peer without Graceful Restart now fires only when
the peer sent no capability. It also fired for a Restart Time of 0, which is
wrong: RFC 4724 §3 calls that value "irrelevant" for a sender that lists no
family, which still keeps our routes. The new text is `peer sent no Graceful
Restart capability (RFC 4724): it will drop our routes as soon as the session is
lost`; **change any alert that matches the old one** (`peer does not support RFC
4724 GracefulRestart`).

The error for a missing `restart_marker` points to the set-up page,
`docs/src/deploy/graceful-restart.md`.
