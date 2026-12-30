# Limit how fast a peer is sent routes

> **You'll need to know:** what a [prefix](../glossary.md#prefix), a
> [session](../glossary.md#session), the [FIB](../glossary.md#fib) and a
> [stale route](../glossary.md#stale-route) are.

**Most deployments should leave `send_rate_limit` unset.** Without it,
`ironbgpd` sends routes as fast as the router reads them. Set it when both of
these are true:

- you send this router large tables that your own side originates; and
- you have **measured, on that router**, that a change made during a large load
  takes effect too late, and that sending the load more slowly helps.

There is no default and no recommended value. The right number belongs to one
router, with its hardware, software and table size.

## The problem it solves

A router handles a route in two steps:

1. Its BGP process **reads** the route from the session.
2. It **installs** the route in its forwarding table (the FIB). Only then does
   the route affect traffic.

Some routers read much faster than they install. Send such a router a large
table at full speed and it soon holds a queue of routes that it has read and
not installed. If you announce one more route now, for example to block an
attack, `ironbgpd` sends it at once, and the router puts it behind that queue.

```text
Full speed:   ironbgpd ══════▶ router reads ══▶ [long queue] ──▶ installs
                                                 ↑ your new route waits here

With a limit: ironbgpd ──────▶ router reads ──▶ [short queue] ──▶ installs
                                                 ↑ and here it hardly waits
```

`ironbgpd` cannot see that queue: BGP has no message that says "installed".
Sending the table a little slower than the router installs it keeps the queue
short. The whole table is then in place about as soon as before, because
installing was the slow part all along.

## What the setting means

```toml
[[peers]]
address         = "192.0.2.1"
remote_as       = 64501
send_rate_limit = 9000    # prefixes a second; an invented number, measure yours
```

It is a number of **prefixes a second**, for **this peer**, with IPv4 and IPv6
counted together. An announced prefix and a withdrawn one count the same. Leave
it out for no limit. `0` is refused.

| Held back to the limit | Never waits for the limit |
|---|---|
| The full table a new session is sent | A single change: `OriginateRoute`, `WithdrawOriginatedRoute`, `ironbgp route originate` and `withdraw` |
| The table sent again after a ROUTE-REFRESH or an export policy change | Urgent changes: `OriginateUrgentRoutes`, `WithdrawUrgentRoutes` |
| Ordinary batches, **withdrawals included**: `OriginateRoutes`, `WithdrawOriginatedRoutes` | The routes a new session is sent early because they were last sent as urgent |
| Changes caused by routes from your other peers | [End-of-RIB](../glossary.md#end-of-rib), once the table before it is sent |

So a [controller](../glossary.md#controller) must say what cannot wait. A route
in an ordinary batch waits its turn, however important it is. An urgent call
takes at most 1,024 entries ([Operator's guide](../operator-guide.md)).

### It is easy to mistake for something else

| It is not | Because |
|---|---|
| **A hard ceiling** | Changes that never wait are sent on top. They are taken from the share of the held-back routes, but those always keep a quarter of the limit, so that a full table always finishes. With very many urgent changes the total goes above your number |
| `max_prefixes_v4` / `max_prefixes_v6` | Those limit **how many** routes you **accept from** the peer, and close the session. This limits **how fast** you **send to** it, and never closes anything |
| `advertisement_interval` | That is the least time between two announcements of the **same** prefix. It does nothing for a table in which each prefix is sent once |
| A bandwidth limit | It counts prefixes, not bytes, and has nothing to do with the traffic the router forwards |
| Automatic | `ironbgpd` does not find the number, and does not notice that a router has fallen behind |

## When to leave it off

- **The peer is sent routes that you learned from other networks** (transit, or
  passing on customers' routes). Ordinary withdrawals wait too. When a path
  fails, the peer would hear of it later and keep sending traffic to a dead path.
- **Your tables are small,** or changes during a load are already fast enough.
- **You haven't measured.** Too high a limit does nothing. Too low a limit makes
  every load longer, and that can cost you routes
  ([below](#check-it-against-the-routers-stale-timer)).
- **The router is slow because of something else,** such as another peer's
  routes or a busy CPU. This setting only slows what you send.

## Measure your router

Use a lab router of the **same model and software version** as the real one. A
virtual router shows the method, not the number. Don't try this first on a
router that carries traffic.

You are looking for the **highest rate at which a single change made during a
load still takes effect quickly**.

### What you need

- **A test table** about as large as your real one, with the same prefix lengths
  and attributes, that you can originate in one go.
- **One extra test prefix** that is not in the table.
- **A way to see when the router acts on that prefix.** Either is fine:
  - **Traffic.** Send a steady stream of small packets to an address in the test
    prefix, for example one every 10 ms, and announce a route that discards it.
    The change took effect at the first lost packet. This is the best evidence.
  - **The forwarding table.** Many routers show when an entry was installed.
    Read the FIB, not the BGP table: the BGP table only shows that the route was
    read. Set both clocks by NTP, and check that they agree to better than the
    delays you want to see.

**Don't use the time `ironbgpd` sent the change.** It is quick at every rate, and
the wait you are looking for comes after it.

### Steps

1. **Measure at rest.** With nothing being loaded, announce the test prefix with
   `ironbgp route originate` and note how long until it takes effect. Repeat it
   ten times. This is the best your router does.
2. **Measure at full speed.** Leave `send_rate_limit` unset. Start with the
   router holding none of the table, and load it. While it is loading, announce
   the test prefix, and note:
   - how long until the test prefix took effect; and
   - how long until the **last** route of the table was in the FIB.
3. **Work out where to start.** Divide the size of the table by the second time.
   This is roughly how many routes a second the router installs.
4. **Try limits around that number:** a quarter above it, at it, a quarter below,
   and half of it. For each, set `send_rate_limit`, start the daemon again,
   empty the router's table and repeat step 2.
5. **Repeat each rate at least three times,** in a mixed order, and make several
   changes in each load: early, in the middle and near the end. Look at the
   **slowest** change, not only the usual one.
6. **Load the table again over itself** at the rate you like best. A router may
   treat a second load differently from the first.

If changes are as slow at half the rate as at full speed, the wait has another
cause. Leave the limit unset.

### With the project's lab

If you have a checkout and one of the routers the soak supports, `ironbgp-lab
soak` does the timing for you. It blocks eight addresses during every load and
reports how long traffic took to stop:

```sh
just lab-soak --out <directory> --routes <size of your table> --duration 900 \
    --load-rate <routes a second>
```

`--load-rate` slows the **lab's own controller**, not the daemon, so it can find
a rate without `send_rate_limit`. Without it, loads go at full speed. See the
[soak's README](https://github.com/dbrucknr/ironbgp/blob/main/lab/soak/README.md).
Its routers are containers and virtual machines, so measure again on real
hardware.

## Choose the number

Take the highest rate that kept changes fast in **every** run, and go lower by a
margin, for example a quarter. The router will not always be as idle as in your
lab: it has other peers, other routing protocols and more traffic to deal with.

Don't go much lower than that. Below what the router can install, a lower limit
gains nothing and makes every load longer.

### Check it against the router's stale timer

**Do this before you use a limit in production.** With a limit, a full table
takes at least:

```text
seconds = prefixes in the table ÷ send_rate_limit
```

After a restart, a router with [Graceful Restart](graceful-restart.md) keeps your
old routes only until its **stale timer** ends. If the table has not been sent
again by then, the router **drops the routes still missing**, and if they are
blocks, they lift.

- Add the outage, the wait for the session and the controller's replay to that
  time: [The time budget](graceful-restart.md#the-time-budget).
- Use the **largest** table you may ever have, not today's.
- `ironbgpd` can't check this for you, because a router doesn't tell its peers
  how long its stale timer is. When a table starts to be sent, `ironbgpd` logs
  how many prefixes it has and the least time they take, for each address family:

  ```text
  initial update starts under a send_rate_limit peer=192.0.2.1 afi="ipv4" prefixes=600000 send_rate_limit=9000 least_seconds=67
  ```

  It is an INFO line, so it needs `RUST_LOG=info` ([Logging](logging.md)).
- **Without Graceful Restart** the router has none of your routes until they are
  sent again, so a limit that is too low directly lengthens the time without them.

A session that is lost during a load starts the table from the beginning. If your
sessions often drop, make sure that a load is much shorter than the time they
stay up.

## A worked example

**All of these numbers are invented.** They show the arithmetic, not what any
router does.

A table has 600,000 prefixes. At rest, a change takes effect in 0.1 s.

| `send_rate_limit` | Table complete | Slowest change during the load |
|---|---|---|
| unset | 50 s | 31 s |
| 15,000 | 50 s | 9 s |
| 12,000 | 51 s | 0.3 s |
| 9,000 | 67 s | 0.2 s |
| 6,000 | 100 s | 0.2 s |

1. The router installs about 600,000 ÷ 50 = 12,000 a second.
2. 15,000 is too fast: a queue still forms. 12,000 is the highest that kept
   changes fast. 6,000 is no better than 9,000, and slower to complete.
3. A quarter below 12,000 is **9,000**.
4. The table could grow to 900,000 prefixes: 900,000 ÷ 9,000 = 100 s. The restart
   and the replay take up to 60 s more, so 160 s in all.
5. The router's stale timer is 300 s. 160 s fits, with room to spare. With a timer
   of 150 s it would not: raise the timer, shorten the restart, or do without the
   limit.

## After you set it

- **Test a restart** with a full table and the limit in place, and check that no
  route drops out: [Verify it before you rely on it](graceful-restart.md#verify-it-before-you-rely-on-it).
- **Expect routes to wait in `ironbgpd`.** `ironbgpd_bgp_outbound_pending_prefixes`
  goes up during a load and falls at about your limit. That is the setting at
  work: before, the same routes waited in the router, where you couldn't see
  them.
- **Update your alerts.** The [alert rules](monitoring.md#alerts) warn when a route has
  waited 10 minutes (`IronbgpBacklogOld`). If a full load takes longer than that at
  the limit, raise it. The counter
  `ironbgpd_bgp_send_rate_limited_milliseconds_total` tells you whether the limit is
  the reason: it counts the time routes waited **only** for it, so
  `rate(…[10m]) > 900` means nearly all of the last 10 minutes. A router that stops
  reading raises an alert of its own, whatever the limit.
- **Check that it is in effect.** `ironbgp peer get 192.0.2.1` has a line
  `Send rate limit: 9000 prefixes/s`, and `GetPeer` a field `send_rate_limit`. A peer
  without a limit has neither.
- **Two routers with different limits** hold different routes for longer during a
  load. Allow for that if traffic can go through either.
- **Measure again** after a software upgrade, a hardware change, or when the table
  has grown a lot. The right number changes with all of them.

## If it doesn't help

| What you see | Likely reason | What to do |
|---|---|---|
| Changes are as slow as without a limit | The limit is above what the router installs, or the wait has another cause | Measure again at half the rate. If that doesn't help, remove the limit |
| Single changes are fast, but some blocks are late | They were sent in an ordinary batch | Send them with `OriginateUrgentRoutes` |
| Changes are slow when thousands are made at once | Urgent changes don't wait for the limit, so very many of them can fill the router's queue too | Send as urgent only what can't wait |
| Loads take much longer than table size ÷ limit | The router reads more slowly than the limit, or urgent changes are using part of it | Compare with the limit unset |
| Routes disappear during a restart and come back | The router's stale timer ended before the table was sent | [Check it against the stale timer](#check-it-against-the-routers-stale-timer) |

Why it works this way, and what else was considered: ADR-123 in
[DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md).
