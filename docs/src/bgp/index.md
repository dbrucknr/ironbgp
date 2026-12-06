# BGP for pathvector operators

> **You'll need to know:** nothing yet. If networking is new to you, start with
> [Start here](../start/index.md) and keep the [glossary](../glossary.md) open.

The Internet is made of tens of thousands of separately run networks. Each one is
an [Autonomous System (AS)](../glossary.md#autonomous-system-as).
[BGP](../glossary.md#bgp) is the language their [routers](../glossary.md#router)
use to tell each other which blocks of addresses ([prefixes](../glossary.md#prefix))
they can deliver traffic to, and by which path. pathvector is a program that
speaks BGP: it keeps conversations ([sessions](../glossary.md#session)) with
routers, learns and announces [routes](../glossary.md#route), and picks the best
one for each prefix.

This chapter explains only the parts of BGP that pathvector relies on, in the
order you meet them when you run it. Every page has three layers:

1. a plain-language summary;
2. **How it works**, the mechanism in more detail;
3. **The precise rules**, with the RFC sections and quotations the behaviour
   comes from. If you already know BGP, skip straight to this layer.

The precise rules are written from the RFC text itself, not from memory, as
[AGENTS.md](https://github.com/dbrucknr/pathvector/blob/main/AGENTS.md#rfc-governed-behavior-implementation-and-testing-discipline)
requires of the code. Where an RFC later changed an earlier one, the page says so.

## Pages

| Page | What it covers | Status |
|---|---|---|
| [Sessions and UPDATEs](sessions-and-updates.md) | How two speakers start talking, keep the session alive, report errors, and exchange routes | Complete |
| [Choosing the best path](best-path.md) | How one route is chosen per prefix | Outline |
| [Graceful Restart and End-of-RIB](graceful-restart.md) | Keeping routes while a speaker restarts; the R, F and N bits | Outline |
| [Route reflection](route-reflection.md) | Passing routes between internal peers without a full mesh | Outline |
| [RPKI and origin validation](rpki.md) | Checking that a prefix's origin AS is authorised | Outline |
| [Communities and BLACKHOLE](communities.md) | Tags on routes, the well-known ones, and RFC 7999 BLACKHOLE | Outline |

## Where each concept lives in pathvector

| Concept | Crate | Configuration | Compliance table |
|---|---|---|---|
| Sessions, the state machine, message encoding | `pathvector-session` | `[[peers]]` `address`, `remote_as`, `port`; `[daemon]` `hold_time`, `bgp_id` | [pathvector-session](../gen/rfc/pathvector-session.md) |
| Path attributes and their types | `pathvector-types` | — | [pathvector-types](../gen/rfc/pathvector-types.md) |
| Import and export policy | `pathvector-policy` | `import_default`, `export_default` | [pathvector-policy](../gen/rfc/pathvector-policy.md) |
| Adj-RIB-In, Loc-RIB, Adj-RIB-Out, best path | `pathvector-rib` | — | [pathvector-rib](../gen/rfc/pathvector-rib.md) |
| Graceful Restart, route reflection, BLACKHOLE, the kernel routing table | `pathvectord` | `graceful_restart_time`, `is_rr_client`, `cluster_id`, `blackhole_authorized_prefixes`, `fib_install` | [pathvectord](../gen/rfc/pathvectord.md) |
| RPKI origin validation | `pathvector-rpki` | `[daemon.rpki]` | [pathvector-rpki](../gen/rfc/pathvector-rpki.md) |
| BGP Monitoring Protocol | `pathvector-bmp` | — | [pathvector-bmp](../gen/rfc/pathvector-bmp.md) |

The configuration fields are described in
[crates/pathvectord/README.md, Configuration](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/README.md#configuration).
The status of every RFC the project implements is in the
[RFC requirements index](../gen/rfc/index.md).
