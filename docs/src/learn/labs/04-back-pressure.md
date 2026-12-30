# Lab 4: Back-pressure

> **Run end to end** on 2026-12-29 against the FRR image the topology pins.
> What you should see below is what those runs showed; times will differ on
> your machine. Please report any other difference.

> **You'll need to know:** [Lab 1](01-hello-bgp.md) and [Lab 2](02-originate-withdraw.md),
> and [chapter 8](../08-limits.md) of the course. The
> [flow model](../../how/flow-model.md) page is the reference this lab
> watches.

## Goal

Slow the link between ironbgpd and the router on purpose, send a large
table across it, and watch the [back-pressure](../../glossary.md#back-pressure)
travel back into the daemon: its per-peer queue fills, its pump waits, and
the session still stays up. Then remove the slowdown and watch the queue
drain.

## The analogy

The flow model is a line of **conveyor belts with limited space**. The last
belt is the TCP connection to the router. When you slow that belt down, the
belt feeding it fills up and stops; then the one before that does. Nothing
falls off the end and nothing piles up without limit: every belt has a fixed
size, and a full belt makes the one behind it wait. A
[KEEPALIVE](../../glossary.md#keepalive), the "still there?" of the phone
call, rides the same last belt, but that belt is kept short, so it never has
to wait long.

## Topology

The `lab/frr-block` topology, with the speaker started from
`lab/common/speaker/ironbgpd-metrics.toml` so that its metrics endpoint is reachable from your
machine:

```text
   your shell ── curl :9179/metrics ──┐   ┌── grpcurl / ironbgp :51200
                                      ▼   ▼
                        speaker: ironbgpd, AS 64496
                          eth1 198.51.100.2
                            │   tc netem: delay and rate limit here,
                            │   on what the speaker sends
                          eth1 198.51.100.1
                        router: FRR, AS 64497
```

[`lab/common/speaker/ironbgpd-metrics.toml`](https://github.com/dbrucknr/ironbgp/blob/main/lab/common/speaker/ironbgpd-metrics.toml)
is the frr-block speaker configuration plus `metrics_port = 9179` on all
addresses and gRPC reflection (which lets `grpcurl` call the API without a
`.proto` file). Its addresses and peer are the same, so it drops into this
topology unchanged.

## Steps

### 1. Deploy with metrics turned on

From `lab/frr-block`:

```sh
export CLAB_LABDIR_BASE=/tmp
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-metrics.toml containerlab deploy -t topology.clab.yml
ironbgp() { docker exec clab-ironbgp-frr-block-speaker ironbgp "$@"; }
ironbgp peer list
```

Run `ironbgp peer list` again until it says `Established`; it takes a few
seconds.

**Predict:** is the metrics endpoint up, and which per-peer outbound series
does it show before you send anything?

```sh
curl -s http://clab-ironbgp-frr-block-speaker:9179/metrics | grep -E '^ironbgpd_bgp_outbound_(pending_prefixes|oldest_pending_seconds|queue_full_total)'
```

**What you should see:** the peer `198.51.100.1` Established, and the
outbound gauges at or near zero: nothing is owed to the router yet.
`ironbgpd_bgp_outbound_queue_full_total` may be absent until it first
counts. These series are described in
[`crates/ironbgpd/src/metrics.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/metrics.rs)
(the comment block at the top lists every series).

### 2. Slow the link

`tc` is Linux's traffic-control tool, and `netem` ("network emulator") is a
part of it that adds delay, loss or a rate limit to everything sent out of
an interface. The speaker image installs `iproute2`, which provides `tc`
([`tools/ironbgp-e2e/Dockerfile.ironbgpd`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-e2e/Dockerfile.ironbgpd),
the `ironbgpd` stage). Add 100 ms of delay and a 256 kbit/s limit to what
the speaker sends to the router:

```sh
docker exec clab-ironbgp-frr-block-speaker tc qdisc add dev eth1 root netem delay 100ms rate 256kbit
docker exec clab-ironbgp-frr-block-speaker tc qdisc show dev eth1
```

**Predict:** does the session drop?

**What you should see:** `qdisc netem … delay 100ms rate 256Kbit`, and the
session still Established in `ironbgp peer list`. KEEPALIVEs are tiny
(19 octets) and nothing else is being sent yet. If `tc` fails with
`Operation not permitted` or an unknown qdisc, your host kernel lacks the
`sch_netem` module or the container lacks the `NET_ADMIN` capability; see
the note at the end.

### 3. Send a large table across the slow link

[`lab/common/hosts/burst.py`](https://github.com/dbrucknr/ironbgp/blob/main/lab/common/hosts/burst.py)
loads many routes through `OriginateRoutes`, the batch API call, using a
pinned `grpcurl` container on containerlab's management network. Each route
is a `/32` with the community `64496:666`, so the lab router accepts it.
Load 400,000 of them from `10.0.0.0/8` (private addresses, RFC 1918), enough
to keep this slow link busy for about a minute:

```sh
IRONBGP_ADDRESS=http://clab-ironbgp-frr-block-speaker:51200 \
  python3 ../common/hosts/burst.py load --count 400000 --range 10.0.0.0/8
```

**Predict:** the load returns in about 20 seconds. Has the router received the routes
by the time it returns?

**What you should see:** `originated 400000 routes in 40 requests …`
(`burst.py` sends 10,000 per request by default). The call returns once the
routes are in ironbgpd's tables; it does not wait for the router. A
successful `OriginateRoutes` acknowledges that the daemon accepted and
applied the batch, not that any peer has it
([chapter 6](../06-api-origination.md) covers what each answer proves).

Now watch the queue, every two seconds, while the router catches up:

```sh
watch -n 2 "curl -s http://clab-ironbgp-frr-block-speaker:9179/metrics | grep -E '^ironbgpd_bgp_(outbound_pending_prefixes|outbound_oldest_pending_seconds|outbound_queue_full_total|updates_sent_total)'"
```

and, in another terminal, the router's count:

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp summary"
```

**Predict:** which of these grows, which falls, and in what order?

**What you should see:**

- `ironbgpd_bgp_outbound_pending_prefixes{…afi="ipv4"…}` is over
  100,000 when the load returns, then falls as UPDATEs leave.
- `ironbgpd_bgp_outbound_oldest_pending_seconds` grows: the oldest owed
  prefix has been waiting that long.
- `ironbgpd_bgp_outbound_queue_full_total` rises. Each increment is a
  turn of the pump that left work waiting because the session's UPDATE
  channel had no room (`fn pump_peer_within` in
  [`crates/ironbgpd/src/daemon/pump.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/pump.rs)
  calls `metrics::on_outbound_queue_full` when `room == 0`). The metric's
  own description calls it "back-pressure, not an error".
- `ironbgpd_bgp_updates_sent_total` climbs steadily, and FRR's
  `State/PfxRcd` for `198.51.100.2` climbs with it, much more slowly than
  without the rate limit.
- `ironbgp peer list` still shows the session Established throughout.

### 4. Ask where one prefix is waiting

While the queue is still draining, ask the daemon about the last prefix of
the load (the 400,000th address after `10.0.0.0`, which is `10.6.26.128`). `GetExportStatus` reads the same structures the pump sends
from:

```sh
docker run --rm -i --network clab \
  fullstorydev/grpcurl@sha256:085e183ca334eb4e81ca81ee12cbb2b2737505d1d77f5e33dabc5d066593d998 \
  -plaintext -d '{"peer_address":"198.51.100.1","prefixes":["10.6.26.128/32"]}' \
  clab-ironbgp-frr-block-speaker:51200 ironbgp.v1.OriginationService/GetExportStatus
```

**Predict:** `QUEUED` or `SENT`? If queued, in which queue?

**What you should see:** while it waits, `"delivery": "EXPORT_DELIVERY_QUEUED"`
with a `queue` such as `EXPORT_QUEUE_CHANGES` (changed outside a table walk,
waiting for room in the session). Once the router has caught up,
`EXPORT_DELIVERY_SENT`. The enums are documented in
[`proto/ironbgp/v1/management.proto`](https://github.com/dbrucknr/ironbgp/blob/main/proto/ironbgp/v1/management.proto)
(`enum ExportDelivery`, `enum ExportQueue`). Note what `SENT` means there:
"a local handoff": the UPDATE was given to the session, and may still be in
its queue or the kernel's send buffer.

### 5. Force a whole-table walk across the slow link

Ask FRR to reset the session. When it comes back, ironbgpd sends the
whole table again as a paced *table walk* (a cursor moving through the
table in prefix order, [ADR-022](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds)):

```sh
docker exec clab-ironbgp-frr-block-router vtysh -c "clear bgp 198.51.100.2"
```

While it re-sends, block one more address and time how long it takes to
reach the router:

```sh
ironbgp route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666
docker exec clab-ironbgp-frr-block-router vtysh -c "show bgp ipv4 unicast 203.0.113.10/32"
```

**Predict:** does the single new route wait behind all 400,000 walked
prefixes?

**What you should see:** `ironbgpd_bgp_outbound_walk_prefixes_remaining`
appears and falls as the walk proceeds. The single route reaches the router
well before the walk ends: while a walk and later changes are both pending,
one UPDATE in four carries the later changes (the "Lanes" section of the
[flow model](../../how/flow-model.md#lanes-what-is-separated-today-and-what-is-not)).
In our runs it took about 8 seconds, and the whole table more than a minute.

Those 8 seconds are the bytes that had already left ironbgpd's pump when the
route was made, and which nothing can overtake: the UPDATEs in the session's
channel (16), what the kernel holds unsent, and what is on its way across the
slow link. To see the last two:

```sh
docker exec clab-ironbgp-frr-block-speaker ss -tnmi dst 198.51.100.1
```

`notsent` is what the kernel has not sent yet, and `unacked` counts the
segments on their way. ironbgpd bounds the first. The second is up to TCP and
the receive window the router offers.

### 6. Remove the slowdown

```sh
docker exec clab-ironbgp-frr-block-speaker tc qdisc del dev eth1 root
```

Do this while the walk is still going. **What you should see:** nothing for
about 10 to 20 seconds, then the walk's `remaining` drops to 0 almost at once
and FRR's `State/PfxRcd` reaches 400,001. The pause isn't ironbgpd's: removing
`netem` throws away the packets it was holding, and TCP waits before it sends
them again.

## What it teaches

- **Every belt has a fixed size, and a full one makes the previous one
  wait.** The session's UPDATE channel holds 16 UPDATEs
  (`UPDATE_CHANNEL` in
  [`crates/ironbgp-session/src/transport/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/mod.rs)).
  The kernel takes no more once it holds 64 KiB not yet sent; the last write
  can take it past that (`NOTSENT_LOWAT`, set with
  `TCP_NOTSENT_LOWAT` in
  [`crates/ironbgp-session/src/transport/link.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/link.rs)).
  When both are full the pump stops and the prefix stays owed; it resumes
  when 64 slots, or half the channel if that is fewer, are free
  (`LOW_WATER` in
  [`crates/ironbgpd/src/daemon/pump.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/pump.rs)).
- **The outbound queue cannot overflow.** It holds one entry per prefix, so a
  prefix changed twice before it is sent is still one entry, sent as it then
  is ([`crates/ironbgpd/src/daemon/outbound_queue.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/outbound_queue.rs)).
  This is the "sizes never decide correctness" rule from
  [ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages):
  a smaller channel would make the send slower, never wrong.
- **The session stays up while it waits.** The short kernel buffer means a
  KEEPALIVE written behind queued UPDATEs waits for about that much to
  drain, not for the table.
  A peer that stops reading *entirely* is a different case: ironbgpd
  disconnects it once its TCP has acknowledged no whole message for the
  SendHoldTime (RFC 9687; at least 8 minutes), and reports it as
  `ironbgp_session_send_hold_expired_total`
  ([ADR-067](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-067--a-message-is-sent-for-the-sendholdtimer-when-the-peers-tcp-has-acknowledged-it)).
- **A single change does not wait for a whole walk.** It takes turns with
  the walk, one UPDATE in four, but it is a turn, not a priority lane.

## The automated versions

- The loadtest fixture
  [`table-dump-larger-than-update-channel.toml`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/fixtures/table-dump-larger-than-update-channel.toml)
  checks that a table larger than the UPDATE channel reaches a reconnecting
  peer whole, with the queue seen full at least once.
- [`stalled-peer-closed-by-send-hold-timer.toml`](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/fixtures/stalled-peer-closed-by-send-hold-timer.toml)
  is the extreme of this lab: a peer that stops reading for good, closed by
  the SendHoldTimer and not earlier.
- `just lab-soak-dashboard` ([lab/soak](https://github.com/dbrucknr/ironbgp/blob/main/lab/soak/README.md))
  draws the same metrics live in Grafana during a soak.

Run a fixture as its header says, for example:

```sh
cargo build --release -p ironbgpd -p ironbgp-loadtest
./target/release/soak --reproduce tools/ironbgp-loadtest/fixtures/table-dump-larger-than-update-channel.toml
```

([fixtures README](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/fixtures/README.md)).

## Cleanup

Remove the routes, then the lab:

```sh
IRONBGP_ADDRESS=http://clab-ironbgp-frr-block-speaker:51200 \
  python3 ../common/hosts/burst.py unload --count 400000 --range 10.0.0.0/8
ironbgp route withdraw 203.0.113.10/32
containerlab destroy -t topology.clab.yml --cleanup
```

Destroying the lab removes the `netem` qdisc with the container.

**If `tc` was refused.** containerlab normally starts `linux` nodes with the
privileges that let the entrypoint script add addresses, which is the same
`NET_ADMIN` capability `tc` needs; the speaker's
[`entrypoint.sh`](https://github.com/dbrucknr/ironbgp/blob/main/lab/common/speaker/entrypoint.sh)
already runs `ip addr add`. If your host has no `sch_netem` module, load it
on the host with `sudo modprobe sch_netem`.
