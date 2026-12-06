# How pathvector works

> **You'll need to know:** [Start here](../start/index.md) and the
> [glossary](../glossary.md) terms [RIB](../glossary.md#rib),
> [session](../glossary.md#session) and [UPDATE](../glossary.md#update).

**In short.** pathvector is a set of Rust crates. The protocol pieces (types,
policy, the routing tables, the BGP session) are libraries with no daemon
logic in them; `pathvectord` wires them together with a management API, the
Linux kernel and supervision; `pathvector` is a command-line client. One event
loop owns the routing state; each BGP session runs in its own task.

The detailed, code-level description is
[ARCHITECTURE.md](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md),
and the reasons behind each design choice are the ADRs in
[DECISIONS.md](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md).
This chapter is a guided path through them.

## The crates

Compile-time dependencies (an arrow points from a crate to one that uses it):

```text
pathvector-types ──▶ pathvector-policy ──▶ pathvector-rib ──┐
       │                                                     ├──▶ pathvectord
       └───────────▶ pathvector-session ─────────────────────┘        ▲
                                                                       │
pathvector-sys (kernel: rtnetlink FIB, TCP MD5) ───────────────────────┤
pathvector-rpki (RTR client) ──────────────────────────────────────────┘

pathvector-credentials ──▶ pathvector-sys, pathvector-client, pathvectord

pathvectord ◀── gRPC at run time ──▶ pathvector-client ──▶ pathvector (CLI)

pathvector-bmp: a BMP station built on pathvector-session's codec and
                pathvector-rib's Adj-RIB-In; nothing depends on it
```

[Crate map](crates.md) has one line per crate; ARCHITECTURE.md's
[Crate dependency graph](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md#crate-dependency-graph)
is the authoritative version. `pathvector-client` deliberately depends on no
BGP crate: it treats the daemon's answers as untrusted input.

## Inside pathvectord

```text
          ┌──────────── pathvectord process ─────────────────────────────┐
 gRPC ───▶│ management API (tonic) ──┐                                   │
          │                          ▼                                   │
          │            DaemonState (RIBs, policies, peers)               │
          │            behind one RwLock; the event loop                 │
          │            applies session events in bounded batches         │
          │                 ▲                        │                   │
          │     events      │                        │ UPDATEs to send   │
          │   ┌─────────────┴──────┐        ┌────────▼─────────┐         │
 BGP ◀───▶│   │ session task, peer A│  …    │ session task,    │◀──▶ BGP │
          │   └────────────────────┘        │ peer B           │         │
          │                                 └──────────────────┘         │
          │   kernel FIB writer · health · metrics · supervision        │
          └──────────────────────────────────────────────────────────────┘
```

## Pages in this chapter

| Page | Status | Covers |
|---|---|---|
| [A route's lifecycle](route-lifecycle.md) | First version | An originated route from the API call to the router's FIB, and back out |
| [Crate map](crates.md) | Complete | One line per crate, with READMEs and RFC tables |
| [Receiving routes](inbound.md) | Stub | An UPDATE from a peer through decoding, the FSM, import policy and best path |
| [The flow model](flow-model.md) | First version | Every queue between a peer, a controller and the routing state: its bound, what happens at the bound, and the metrics that show where work is backing up |
| [Restart and persistence](restart.md) | Stub | What survives a restart, the replay hold, Graceful Restart from pathvector's side |
| [Supervision, health and shutdown](supervision.md) | Stub | Task ownership, liveness and readiness, the coordinated shutdown |
