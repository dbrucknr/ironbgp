# Lab 7: Under attack

> **Run end to end** on 2026-12-29 against the FRR image the topology pins.
> What you should see below is what those runs showed; times will differ on
> your machine. Please report any other difference.

> **You'll need to know:** [Lab 2](02-originate-withdraw.md) and
> [Lab 4](04-back-pressure.md), and chapters [6](../06-api-origination.md) and
> [8](../08-limits.md) of the course.

## Goal

Block one address at the worst moment: the router reads slowly and is still
owed most of a large table. Send the block two ways, as an ordinary change and
as an urgent one, and compare. Then reset the session in the middle and see
what comes back first. About 20 minutes.

## The analogy

A [prefix](../../glossary.md#prefix) that has to be blocked now is an
ambulance, and the table being sent is the traffic. An ordinary batch joins
the back of the queue. An urgent change gets three of every four places at the
front while it lasts. It still can't pass the cars that are already on the
bridge: what the session and the kernel have taken goes first.

## Topology

The standard `lab/frr-block` topology. This time the two traffic hosts matter:

```text
             speaker: ironbgpd, AS 64496
               │   slow link: 256 kbit/s, 20 ms
 source ──── router: FRR, AS 64497 ──── sink: 203.0.113.10 and .11
   pings both addresses, five times a second
```

Remember which link is slow: only the one that carries BGP. The pings cross
the router at full speed until it has the block.

## Steps

Remove any lab still deployed (`just demo-down`). Run from `lab/frr-block`.

### 1. Deploy, and start the traffic

```sh
export CLAB_LABDIR_BASE=/tmp
export IRONBGP_ADDRESS=http://clab-ironbgp-frr-block-speaker:51200
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-metrics.toml containerlab deploy -t topology.clab.yml
ironbgp() { docker exec clab-ironbgp-frr-block-speaker ironbgp "$@"; }
ironbgp peer list
```

Run `ironbgp peer list` again until it says `Established`; it takes a few
seconds.

The `ironbgp` client has no urgent command, so this lab calls the API with
`grpcurl`, in the pinned container that Lab 4 used. One helper sends a
request, and one writes the request for a block (`4226810522` is the community
`64496:666` as one number):

```sh
api() {
  docker run --rm -i --network clab \
    fullstorydev/grpcurl@sha256:085e183ca334eb4e81ca81ee12cbb2b2737505d1d77f5e33dabc5d066593d998 \
    -plaintext -d "$2" clab-ironbgp-frr-block-speaker:51200 ironbgp.v1.OriginationService/$1
}
block() {
  echo "{\"routes\":[{\"prefix\":\"$1/32\",\"next_hop\":\"198.51.100.2\",\"communities\":[4226810522]}]}"
}
```

In two more terminals, ping both addresses and leave them running:

```sh
docker exec -it clab-ironbgp-frr-block-source ping -D -i 0.2 203.0.113.10
```

```sh
docker exec -it clab-ironbgp-frr-block-source ping -D -i 0.2 203.0.113.11
```

**What you should see:** replies from both. `-D` prints the time of each one,
so the last reply tells you when a block took effect.

### 2. Slow the router down, and load a large table

```sh
docker exec clab-ironbgp-frr-block-speaker tc qdisc add dev eth1 root netem delay 20ms rate 256kbit
python3 ../common/hosts/burst.py load --count 400000 --range 10.0.0.0/8
```

The load returns after about 20 seconds, with most of the table still owed to
the router. **Go straight on to step 3**: the rest takes less than a minute.

### 3. Block one address each way

`.11` goes first, as an ordinary batch. `.10` goes second, as urgent.

**Predict:** which one stops answering first?

```sh
date +%s; api OriginateRoutes "$(block 203.0.113.11)"
date +%s; api OriginateUrgentRoutes "$(block 203.0.113.10)"
```

**What you should see:** both calls answer in under a second, with `"count":
1`. That answer means ironbgpd has the route. It doesn't mean the router has
it. Then watch the pings:

| Block | Made | Pings stopped, in two runs |
|---|---|---|
| `203.0.113.10`, urgent | second | after about 23 seconds |
| `203.0.113.11`, ordinary | first | after about 47 seconds, with the end of the table |

The urgent block overtook the ordinary one, which had to wait for the whole
table.

**Why not at once?** Because of the bytes that had already left ironbgpd's
hands. Nothing can overtake those: the UPDATEs in the session's channel, and
above all what TCP had put on its way. As long as the router offers a large
receive window, TCP fills it, and FRR here offered more than 1 MB. On this
link that is over 30 seconds of data. [Lab 4](04-back-pressure.md#5-force-a-whole-table-walk-across-the-slow-link)
shows how to look. ironbgpd bounds its own share, and the rest is between TCP
and the router: when we held the router's window to about 128 KB, the urgent
block took 13 seconds and the ordinary one still 47.

### 4. Unblock

Once `.11` has stopped answering too, take the block on `.10` away:

```sh
api WithdrawUrgentRoutes '{"prefixes":["203.0.113.10/32"]}'
```

**What you should see:** `.10` answers again in less than a second: the link
is idle now. Block it again for the next step:

```sh
api OriginateUrgentRoutes "$(block 203.0.113.10)"
```

### 5. Reset the session in the middle

An attack can take the session down as well. Note the time, and make the router
drop it:

```sh
RESET=$(date +%s)
docker exec clab-ironbgp-frr-block-router vtysh -c "clear bgp 198.51.100.2"
```

**Predict:** this configuration has no
[Graceful Restart](../../glossary.md#graceful-restart). What happens to the
two blocks while the session is down? Which one comes back first?

**What you should see:**

- The session is back within about a second, long before FRR has removed the
  400,000 routes it had from the old one.
- **`.10` stays blocked all the way through.** ironbgpd remembers up to 10,000
  routes per family that were last originated with the urgent call, and sends
  them to a new session first. In both our runs the block was there again
  before FRR got round to removing it, so the kernel never lost it.
- **`.11` answers again for about a minute.** FRR removed it, and it waits for
  its place in the table.

Once `.11` is blocked again, look at FRR's own record since the reset. There is
a `Deleted` line for `.11` and none for `.10`:

```sh
docker logs --since $RESET clab-ironbgp-frr-block-fibmon | grep 203.0.113
```

Don't count on that race in your own network. A router that removes routes
faster, or a session that stays down longer, leaves a gap for `.10` too. The
setting that closes it is Graceful Restart: see [Lab 3](03-restarts.md).

### 6. Ask for too much urgency

If everything is urgent, nothing is. An urgent call takes at most 1,024
routes:

```sh
api OriginateUrgentRoutes "$(python3 -c '
import json
print(json.dumps({"routes": [{"prefix": f"198.18.{i // 256}.{i % 256}/32",
                              "next_hop": "198.51.100.2"} for i in range(1025)]}))')"
```

**What you should see:**

```text
ERROR:
  Code: OutOfRange
  Message: 1025 entries, and an urgent batch has at most 1024; nothing was originated
```

It is refused whole, so a caller never has to work out which part was taken.

## What it teaches

- **An accepted call and a blocked address are two events.** Measure the
  second. `GetExportStatus` ([Lab 4](04-back-pressure.md#4-ask-where-one-prefix-is-waiting))
  says whether a route has been handed to the session, and only the router
  can say that it is in place.
- **Order is a choice the caller makes.** ironbgpd can't tell which of 400,000
  routes matters most. `OriginateUrgentRoutes` is how you say so
  ([ADR-122](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-122--urgent-changes-are-a-class-the-caller-asks-for-with-three-quarters-of-a-session-while-they-last)).
- **The backlog waits where it can be overtaken.** It stays in ironbgpd, not
  in the kernel, and that is what makes the urgent block possible.
- **A slow router is still the limit.** ironbgpd can put the right route first.
  It can't make the router read faster. If your router slows down when it is
  sent too much at once, see
  [the send rate limit](../../deploy/send-rate-limit.md).

## What this lab does not show

- **Real routers.** FRR in a container is not the hardware in your network,
  and the slow link only stands in for a busy router. Time your own router.
- **A flooded link.** The BGP link here is slow but loses nothing. An attack
  that fills the link carrying the session can cost you the session itself.
- **ironbgpd restarting mid-attack.** The list of urgent routes is not kept
  over a restart, so whatever drives ironbgpd has to send them again, with the
  urgent call.

## Cleanup

Stop the pings, then:

```sh
containerlab destroy -t topology.clab.yml --cleanup
```
