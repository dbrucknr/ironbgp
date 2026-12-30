# Labs: ironbgp with a real router

> **You'll need to know:** [chapter 0](../index.md) of the course, and a Linux
> machine with Docker and [containerlab](https://containerlab.dev), set up as
> in [the containerlab tutorial](../../tutorials/containerlab/index.md#2-install-and-prerequisites).

**TL;DR**

1. Seven small labs, each built on the containerlab lab in `lab/frr-block`: ironbgpd and one FRR router.
2. They climb from "watch a session come up" to back-pressure, failure drills and blocking a target in the middle of a flood of routes.
3. Each one: predict what will happen, run the command, compare.

**What you'll be able to do after this**

- Bring up ironbgpd next to a real router and read what each side reports.
- Cause the events the course chapters describe (a withdrawal, a restart, a
  slow link, a dead link) and recognise them from the outside.
- Tear the lab down cleanly.

## Why labs

Reading the code tells you what ironbgp should do. A lab shows you what a
router actually sees. Each lab here is small and self-contained, starts from
the same topology, and ends by cleaning up after itself, so you can do them
in any order once you have done Lab 1.

## The ladder

| Lab | What you do | Course chapters it exercises |
|---|---|---|
| [1. Hello BGP](01-hello-bgp.md) | Bring up ironbgpd and one FRR router; watch the session come up and one route appear | [1](../01-bgp.md), [2](../02-session.md) |
| [2. Originate and withdraw](02-originate-withdraw.md) | Announce and withdraw a route through the CLI or API; watch the router's table change | [5](../05-outbound.md), [6](../06-api-origination.md) |
| [3. Restarts](03-restarts.md) | Stop with `withdraw`, with `retain`, and with SIGKILL; watch stale routes, End-of-RIB and exit codes | [7](../07-restart.md) |
| [4. Back-pressure](04-back-pressure.md) | Slow the link with `tc netem`; watch the flow-model metrics | [8](../08-limits.md), [9](../09-observe.md) |
| [5. Policy and communities](05-policy-communities.md) | A BLACKHOLE-style route with a community; policy on both sides | [3](../03-inbound.md), [5](../05-outbound.md) |
| [6. Failure drills](06-failure-drills.md) | A NOTIFICATION from the peer, a dead link, a malformed configuration | [2](../02-session.md), [9](../09-observe.md) |
| [7. Under attack](07-under-attack.md) | Block a target while a slow router is still taking a large table; compare an urgent change with an ordinary one; reset the session in the middle | [5](../05-outbound.md), [6](../06-api-origination.md), [8](../08-limits.md) |

[Chapter 10, the capstone lab](../10-capstone.md), strings several of these
together into one run.

## Verification status

Each lab says at the top whether its steps have been run end to end. A lab
marked **Not yet verified** was written from the code, the lab files and the
tutorial, but has not yet been run as written; treat its "What you should
see" as a prediction, and please report any difference. A lab that only
reuses commands from the [containerlab tutorial](../../tutorials/containerlab/index.md),
whose output was recorded from real runs, says so.

## Proprietary router images

The labs use [FRR](https://frrouting.org), which is open source and pulled
automatically. The repository also has labs for routers whose container
images are proprietary (for example `lab/xrd`, for Cisco XRd). Those images
are not redistributable: you need your own licensed copy, and nothing in
these labs depends on them. Where a lab mentions one, it is an optional
extra.

## Public-safe values

Every address and AS number in the labs is reserved for documentation
(RFC 5737, RFC 3849, RFC 5398): ironbgpd is AS 64496 and the router is
AS 64497. Nothing here can clash with a real network.
