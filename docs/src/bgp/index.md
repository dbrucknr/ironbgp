# BGP for ironbgp operators

> **You'll need to know:** nothing yet. If networking is new to you, start with
> [Start here](../start/index.md) and keep the [glossary](../glossary.md) open.

The Internet is made of tens of thousands of separately run networks. Each one is
an [Autonomous System (AS)](../glossary.md#autonomous-system-as).
[BGP](../glossary.md#bgp) is the language their [routers](../glossary.md#router)
use to tell each other which blocks of addresses ([prefixes](../glossary.md#prefix))
they can deliver traffic to, and by which path. ironbgp is a program that
speaks BGP: it keeps conversations ([sessions](../glossary.md#session)) with
routers, learns and announces [routes](../glossary.md#route), and picks the best
one for each prefix.

This chapter explains only the parts of BGP that ironbgp relies on, in the
order you meet them when you run it. Every page has three layers:

1. a plain-language summary;
2. **How it works**, the mechanism in more detail;
3. **The precise rules**, with the RFC sections and quotations the behaviour
   comes from. If you already know BGP, skip straight to this layer.

The precise rules are written from the RFC text itself, not from memory, as
[AGENTS.md](https://github.com/dbrucknr/ironbgp/blob/main/AGENTS.md#rfc-governed-behavior-implementation-and-testing-discipline)
requires of the code. Where an RFC later changed an earlier one, the page says so.

## Pages

| Page | What it covers | Status |
|---|---|---|
| [Sessions and UPDATEs](sessions-and-updates.md) | How two speakers start talking, keep the session alive, report errors, and exchange routes | Complete |
| [Choosing the best path](best-path.md) | How one route is chosen per prefix | Outline |
| [Graceful Restart and End-of-RIB](graceful-restart.md) | Keeping routes while a speaker restarts; the R, F and N bits; Hard Reset | Complete |
| [Route reflection](route-reflection.md) | Passing routes between internal peers without a full mesh | Outline |
| [RPKI and origin validation](rpki.md) | Checking that a prefix's origin AS is authorised | Outline |
| [Communities and BLACKHOLE](communities.md) | Tags on routes, the well-known ones, and RFC 7999 BLACKHOLE | Outline |

## Where each concept lives in ironbgp

| Concept | Crate | Configuration | Compliance table |
|---|---|---|---|
| Sessions, the state machine, message encoding | `ironbgp-session` | `[[peers]]` `address`, `remote_as`, `port`; `[daemon]` `hold_time`, `bgp_id` | [ironbgp-session](../gen/rfc/ironbgp-session.md) |
| Path attributes and their types | `ironbgp-types` | — | [ironbgp-types](../gen/rfc/ironbgp-types.md) |
| Import and export policy | `ironbgp-policy` | `import_default`, `export_default` | [ironbgp-policy](../gen/rfc/ironbgp-policy.md) |
| Adj-RIB-In, Loc-RIB, Adj-RIB-Out, best path | `ironbgp-rib` | — | [ironbgp-rib](../gen/rfc/ironbgp-rib.md) |
| Graceful Restart, route reflection, BLACKHOLE, the kernel routing table | `ironbgpd` | `graceful_restart_time`, `is_rr_client`, `cluster_id`, `blackhole_authorized_prefixes`, `fib_install` | [ironbgpd](../gen/rfc/ironbgpd.md) |
| RPKI origin validation | `ironbgp-rpki` | `[daemon.rpki]` | [ironbgp-rpki](../gen/rfc/ironbgp-rpki.md) |
| BGP Monitoring Protocol | `ironbgp-bmp` | — | [ironbgp-bmp](../gen/rfc/ironbgp-bmp.md) |

The configuration fields are described in
[crates/ironbgpd/README.md, Configuration](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#configuration).
The status of every RFC the project implements is in the
[RFC requirements index](../gen/rfc/index.md).
