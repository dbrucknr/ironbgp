# What pathvector does, in plain language

> **You'll need to know:** nothing. This page assumes no networking
> background. Words in links are explained in the [glossary](../glossary.md).

## Routers and routes

The internet is made of many separate networks joined together. A
[router](../glossary.md#router) is the device at a junction that passes each
packet on towards its destination. It cannot know the whole path; it only
knows, for each block of destination addresses, which neighbour to hand the
packet to next.

That knowledge is a [route](../glossary.md#route): "for addresses in this
block, send to that neighbour". A block of addresses is a
[prefix](../glossary.md#prefix), written like `198.51.100.0/24` (256
addresses) or `198.51.100.7/32` (exactly one address). The neighbour is the
[next hop](../glossary.md#next-hop). The table of routes a router forwards by
is its [FIB](../glossary.md#fib).

When several routes contain the same destination, the router uses the most
specific one: the [longest prefix](../glossary.md#longest-prefix-match). A
route for `198.51.100.7/32` beats a route for `198.51.100.0/24` for that one
address, and leaves the other 255 addresses alone.

## How routers learn routes: BGP

Routers learn most routes from each other, using [BGP](../glossary.md#bgp).
Two routers open a BGP [session](../glossary.md#session) and send each other
[UPDATE](../glossary.md#update) messages: "I can reach these prefixes, here is
how", and later "I can no longer reach that one" (a
[withdrawal](../glossary.md#withdrawal)). Each router chooses the
[best](../glossary.md#best-path) of the routes it hears for each prefix, uses
it, and may pass it on. The [BGP chapter](../bgp/index.md) explains this in
more depth.

A program does not have to be a physical router to take part. Anything that
speaks BGP can open a session with a router and tell it about routes. That is
what pathvector is.

## Why blocking by route works

Suppose traffic to one address should be stopped, for example because it is
under attack. A router can be set up with a [discard
route](../glossary.md#discard-route): a destination that drops every packet sent
to it. If something then tells the router, over BGP, "send traffic for
`198.51.100.7/32` to the discard route", the router installs that route, and
because a `/32` is the most specific match possible, every packet to that
address is dropped. Traffic to every other address is unaffected. Withdraw
the route and traffic flows again.

This technique, destination-based remote triggered black hole (RTBH)
filtering, is described in RFC 5635 §3.1: "a BGP route for the address to be filtered
is announced, with the next-hop set as the discard route. This causes traffic
to the announced network prefix to be forwarded to the discard interface". The
same RFC notes the cost: all traffic to that destination, "attack traffic AND
legitimate traffic", is dropped. Routes can also carry a
[community](../glossary.md#community) such as
[BLACKHOLE](../glossary.md#blackhole) to mark them for this treatment; whether
a network honours it is that network's choice (RFC 7999 §3.1).

Blocking by *source* address is a different technique: it needs the router to
check where packets come from (unicast reverse path forwarding, RFC 5635 §4),
and it drops all traffic to and from that address.

## What pathvector does

pathvector is a BGP implementation written in Rust. Its daemon,
`pathvectord`, keeps BGP sessions with routers and offers a management API.
In the deployment this project is preparing for, a separate
[controller](../glossary.md#controller) decides which addresses to block and
asks pathvectord, through that API, to
[originate](../glossary.md#origination) a route for each one. pathvectord
sends those routes to the router over BGP; the router installs them and drops
the traffic. When the controller removes a block, pathvectord withdraws the
route.

```text
  decides what to block          speaks BGP                forwards traffic
 ┌────────────────────┐  gRPC   ┌─────────────┐   BGP    ┌──────────────────┐
 │     controller     │ ──────▶ │ pathvectord │ ───────▶ │      router      │
 │  (not pathvector)  │  API    │             │ UPDATEs  │  installs routes │
 └────────────────────┘         └─────────────┘          │  in its FIB      │
                                                         └────────┬─────────┘
                                                                  │
          traffic to 198.51.100.7 ──────────────────────────────▶ ✕ dropped
          traffic to other addresses ───────────────────────────▶ forwarded
```

pathvector can do more than this one job: it can also receive routes from
peers, choose best paths, install routes into a Linux routing table, check
routes against [RPKI](../glossary.md#rpki), and act as a
[BMP](../glossary.md#bmp) monitoring station. [What pathvector is
for](../overview/features.md) lists the uses and their status.

## Where to go next

| If you want to… | Read |
|---|---|
| Learn pathvector step by step, with exercises | [Learn pathvector: a guided course](../learn/index.md) |
| Understand BGP sessions and messages | [Sessions and UPDATEs](../bgp/sessions-and-updates.md) |
| See how a route moves through pathvector | [A route's lifecycle](../how/route-lifecycle.md) |
| Run it on your machine | [Starting the daemon](../dev/daemon.md) |
| Try it against other routers in containers | [Topologies](../topologies/index.md) |
| Deploy it | [Deploying pathvector](../deploy/index.md) |
| Look up a command, API call or RFC | the [Reference](../commands/index.md) chapters |
