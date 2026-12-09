# 0. How to use this course

> **You'll need to know:** nothing. If you can use a terminal and read a
> little Rust, you have everything this course assumes. Words in links are
> explained in the [glossary](../glossary.md).

**TL;DR**

1. Eleven short chapters take you from "what is BGP?" to running pathvector against a real router.
2. Each chapter tells a story with one picture, then points at the exact file and function that does the work.
3. Every chapter ends with exercises you run or predict, and three checks that tell you whether it stuck.

**What you'll be able to do after this**

- Choose the route through the course that fits you: running pathvector, or changing it.
- Find each part of the daemon on a one-page map, and know which chapter explains it.
- Build the two binaries and run your first command against a configuration file.

## Who this course is for

The course is for anyone new to pathvector: an operator who will run it, a new
contributor who will change it, or an engineer who is at home with software
but has not worked with [BGP](../glossary.md#bgp), the protocol routers use to
tell each other which addresses they can reach. No networking background is
assumed. Every term is defined the first time it is used and links to the
[glossary](../glossary.md).

The rest of this book already explains BGP and pathvector's design, in
[BGP for pathvector operators](../bgp/index.md) and
[How pathvector works](../how/index.md). This course does not repeat those
pages. It is a guided path through them and through the code, in an order
that builds up one idea at a time, with something to do at each step.

Three promises hold on every page:

- **Nothing is assumed.** A term is defined in one plain sentence before it
  is used.
- **Chapters are short.** Each takes 10 to 20 minutes. Each opens with a
  three-line TL;DR and what you will be able to do, and ends with three
  checks.
- **Every claim is checkable.** Each behaviour names the file and function
  that implements it, and the RFC section that requires it where there is
  one. An RFC (Request for Comments) is one of the numbered documents that
  define internet protocols; BGP itself is RFC 4271. Where something is
  subtle, unfinished or a known limitation, the chapter says so.

If a claim in this course and the code disagree, the code wins: please open a
pull request or issue so the page can be fixed.

## Pick a route

You do not have to read every chapter. Pick the route that matches what you
are here to do.

| Chapter | Operator route: run it | Contributor route: change it |
|---|:---:|:---:|
| [0. How to use this course](index.md) | ✓ | ✓ |
| [1. BGP in one sitting](01-bgp.md) | ✓ | ✓ |
| [2. The session](02-session.md) | ✓ | ✓ |
| [3. A route's journey in](03-inbound.md) | skim | ✓ |
| [4. Choosing the best path](04-best-path.md) | skim | ✓ |
| [5. A route's journey out](05-outbound.md) | skim | ✓ |
| [6. Originating routes through the API](06-api-origination.md) | ✓ | ✓ |
| [7. Restart and persistence](07-restart.md) | ✓ | ✓ |
| [8. Safety rails and limits](08-limits.md) | skim | ✓ |
| [9. Watching it run](09-observe.md) | ✓ | ✓ |
| [10. Capstone lab](10-capstone.md) | ✓ | ✓ |

- **Operator route** (about two hours, plus the lab): enough to run
  pathvector, tell a healthy daemon from a sick one, and restart it without
  surprising the router it talks to. "Skim" means read the TL;DR, the
  picture and the checks.
- **Contributor route** (about three hours, plus the lab): every chapter in
  order, with the code tours. Before your first change, also read the
  project's [engineering principles](https://github.com/dbrucknr/pathvector/blob/main/ENGINEERING_PRINCIPLES.md),
  the [testing lessons](https://github.com/dbrucknr/pathvector/blob/main/TESTING_LESSONS.md)
  and the [contributing guide](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md).

## How each chapter works

Every chapter has the same shape, so you always know where you are:

1. **TL;DR**: the chapter in three lines.
2. **What you'll be able to do after this**: the goal.
3. **The picture**: one analogy and one diagram.
4. **The story and the code tour**: what happens, in order, with the file
   and function for each step.
5. **Exercises**: two to four things to run, read or predict. Write your
   prediction down before you open the answer. Answers are folded away in
   a block marked **Answer**; click it to open.
6. **You've got it if you can…**: three checks. If you can do all three,
   move on.
7. **Go deeper**: the reference pages that hold the full detail.

Exercises marked **(lab)** need the containerlab tutorial running (see
[chapter 10](10-capstone.md)). After the chapters come six
[labs](labs/index.md), small exercises with a real router that climb from a
first session to failure drills; both routes benefit from them. All other exercises run in a checkout of the
repository, with no router and no containers.

## The pictures used throughout

Each chapter has one central picture. They fit together, so it is worth
meeting them all once:

| Idea | Picture |
|---|---|
| A BGP [session](../glossary.md#session) | A phone call. Both sides ask "still there?" every so often ([KEEPALIVE](../glossary.md#keepalive)); if nobody answers for long enough ([hold time](../glossary.md#hold-time)) the call is over. It ends politely with a goodbye ([NOTIFICATION](../glossary.md#notification)) or because the line goes dead. |
| An [UPDATE](../glossary.md#update) | A set of road signs: "to reach these addresses, go via me". A [withdrawal](../glossary.md#withdrawal) takes a sign down. |
| The [RIBs](../glossary.md#rib) | Filing trays. [Adj-RIB-In](../glossary.md#adj-rib-in) is each neighbour's inbox, the [Loc-RIB](../glossary.md#loc-rib) is the master copy after choosing, and [Adj-RIB-Out](../glossary.md#adj-rib-out) is each neighbour's outbox. |
| [Best-path selection](../glossary.md#best-path) | A tie-break ladder: candidates go down it one rung at a time until one is left. |
| [Graceful Restart](../glossary.md#graceful-restart) | "Keep the lights on while I reboot; I'll tell you when I've re-sent everything" ([End-of-RIB](../glossary.md#end-of-rib)). Stale routes are yesterday's signs, left up until fresh ones arrive. |
| [Communities](../glossary.md#community) | Sticky labels on a route. NO_EXPORT is a label that says "don't pass this on". |
| The [flow model](../how/flow-model.md) | Conveyor belts with limited space. When a belt is full, the one feeding it waits ([back-pressure](../glossary.md#back-pressure)). |
| Shutdown modes | Withdraw: take your signs down as you leave. Retain: leave them up and ask the neighbour to hold them while you are away. |

## The map

This is the whole daemon on one page, with the chapter that explains each
part. A [peer](../glossary.md#peer) is a router pathvector has a BGP session
with; a [controller](../glossary.md#controller) is a separate program that
tells pathvector, through its management API, which routes to announce.

```text
                   controller or the `pathvector` CLI            (ch 6, ch 9)
                                   │ gRPC management API
                                   ▼
 ┌─────────────────────────── pathvectord ───────────────────────────────────┐
 │                                                                           │
 │  management API ──▶ originated routes ──┐       metrics, health, logs     │
 │  (ch 6)              (ch 6, ch 7)       │       (ch 9)                    │
 │                                         ▼                                 │
 │  ┌─ inbox ──────┐  import   ┌──────────────────┐  export  ┌─ outbox ────┐ │
 │  │ Adj-RIB-In   │─ policy ─▶│     Loc-RIB      │─ policy ▶│ Adj-RIB-Out │ │
 │  │ per peer     │  (ch 3)   │ best path (ch 4) │  (ch 5)  │ per peer    │ │
 │  └──────▲───────┘           └──────────────────┘          └──────┬──────┘ │
 │         │ UPDATEs in                                 UPDATEs out │        │
 │  ┌──────┴────────────────────────────────────────────────────────▼──────┐ │
 │  │ session task, one per peer: FSM, timers, message codec       (ch 2)  │ │
 │  └──────▲────────────────────────────────────────────────────────┬──────┘ │
 │         │   bounded queues and back-pressure everywhere (ch 8)   │        │
 │         │   restart, Graceful Restart and shutdown (ch 7)        │        │
 └─────────┼────────────────────────────────────────────────────────┼────────┘
           │                      TCP port 179                      │
           └─────────────────────────── router ◀────────────────────┘
                                 (ch 1; the lab in ch 10)
```

Where these live in the code:

| Part | Crate or file |
|---|---|
| Entry point: reads the configuration, then runs the daemon | [`crates/pathvectord/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/main.rs), `fn main` |
| The routing state the event loop owns | [`crates/pathvectord/src/daemon/state.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/state.rs), `struct DaemonState` |
| The event loop that applies session events to it | [`crates/pathvectord/src/daemon/event_loop/mod.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/daemon/event_loop/mod.rs), `fn run_event_loop` |
| Sessions, the FSM and the message codec | [`crates/pathvector-session`](https://github.com/dbrucknr/pathvector/tree/main/crates/pathvector-session) |
| The RIBs and best-path selection | [`crates/pathvector-rib`](https://github.com/dbrucknr/pathvector/tree/main/crates/pathvector-rib) |
| Import and export policy | [`crates/pathvector-policy`](https://github.com/dbrucknr/pathvector/tree/main/crates/pathvector-policy) |
| The command-line client | [`crates/pathvector`](https://github.com/dbrucknr/pathvector/tree/main/crates/pathvector) |

[Crate map](../how/crates.md) has one line per crate, and
[How pathvector works](../how/index.md) shows the same daemon from the
inside.

## Getting set up

From a checkout of the repository, build the daemon and the command-line
client. This takes a few minutes the first time:

```bash
cargo build -p pathvectord -p pathvector
```

The binaries are `target/debug/pathvectord` (the daemon) and
`target/debug/pathvector` (the client). You need a Rust toolchain; the
[developer guide](../dev/daemon.md) has the details.

## Exercises

### Exercise 0.1: check a configuration without starting anything

`pathvectord check <file>` reads a configuration and reports what a real
start would decide, without opening a port or touching the kernel
([`crates/pathvectord/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/main.rs),
`fn check`, which calls the same `preflight::prepare` as a real start). Run
it on the configuration the containerlab tutorial uses:

```bash
target/debug/pathvectord check lab/common/speaker/pathvectord.toml
echo "exit $?"
```

Predict first: how many peers does it report, and what is the exit status?

<details>
<summary>Answer</summary>

```text
lab/common/speaker/pathvectord.toml: ok (1 peer, 0 warnings)
exit 0
```

The file has one `[[peers]]` table, for the router at `198.51.100.1` in
AS 64497. Exit status 0 means a start would be allowed.

</details>

### Exercise 0.2: predict a refusal

A BGP speaker identifies itself with a BGP Identifier (`bgp_id` in the
configuration), a 32-bit number written like an IPv4 address. Copy the lab
configuration, set the identifier to `0.0.0.0`, and check it again:

```bash
sed 's/^bgp_id .*$/bgp_id = "0.0.0.0"/' lab/common/speaker/pathvectord.toml > /tmp/zero-id.toml
target/debug/pathvectord check /tmp/zero-id.toml
echo "exit $?"
```

Predict: is it accepted? If not, which RFC does the error cite?

<details>
<summary>Answer</summary>

```text
invalid config /tmp/zero-id.toml: 1 error
error: [daemon] bgp_id: 0.0.0.0 is zero, and a BGP Identifier must be non-zero (RFC 6286 §2.1)
exit 1
```

The check is `fn check_bgp_id` in
[`crates/pathvectord/src/validation/daemon.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/validation/daemon.rs).
RFC 6286 §2.1 says the identifier is "a 4-octet, unsigned, non-zero
integer"; it relaxed RFC 4271's rule that it be an IP address, so zero is the
only value refused. Try `local_as = 0` too: it is refused with RFC 7607 §2
(`enum Unusable` in
[`crates/pathvectord/src/validation/asn.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/validation/asn.rs)).

</details>

### Exercise 0.3: the daemon has no `--help`

Predict what `target/debug/pathvectord --help` prints. Then read the top of
`fn main` in
[`crates/pathvectord/src/main.rs`](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/src/main.rs)
and run it.

<details>
<summary>Answer</summary>

```text
failed to read --help: No such file or directory (os error 2)
```

with exit status 1. `pathvectord` takes exactly one of `<config.toml>`,
`check <config.toml>` or `sidecar …` (the `USAGE` constant in `main.rs`).
Anything that is not `check` or `sidecar` is treated as the path of a
configuration file, so `--help` is a file name that does not exist. Running
it with no argument at all prints the usage. The client, `pathvector`, does
have `--help`.

</details>

## You've got it if you can…

- Say which route through the course fits you, and name the chapters on it.
- Point on the map to where a route from a controller enters the daemon, and
  where it leaves for the router.
- Run `pathvectord check` on a configuration and explain its exit status.

## Go deeper

- [What pathvector does, in plain language](../start/index.md): the problem
  pathvector solves, with no networking background needed.
- [How pathvector works](../how/index.md) and the [crate map](../how/crates.md).
- [Glossary](../glossary.md): every term this course uses.
