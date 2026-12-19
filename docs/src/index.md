# Welcome

This is the handbook for [ironbgp](https://github.com/dbrucknr/ironbgp),
a BGP implementation in Rust. It is written for two kinds of reader: someone
new to routing who wants to understand what ironbgp does, and someone who
works with BGP or on ironbgp and needs a command, an API call or an RFC
clause. The documents in the repository stay authoritative; this book links to
them, and the pages marked *rendered* are built from them each time the book is
built.

## Running ironbgp?

**Start with the [Operator's guide](operator-guide.md).** One chapter takes a
network engineer who has never seen ironbgp from an empty host to a running,
monitored daemon announcing routes to a router: install, a complete annotated
configuration, security, the systemd unit, verifying at the router, the API a
controller uses, metrics and alerts, restarts and upgrades, troubleshooting,
and the known limits.

## Other ways in

**Want to see it work first?** `just demo` blocks traffic on a real router in
about a minute ([what you need](tutorials/containerlab/index.md#2-install-and-prerequisites)).

**New to ironbgp?** Take [Learn ironbgp: a guided
course](learn/index.md). Eleven short chapters, each with exercises, lead from
"what is BGP?" to running ironbgp against a router. It has an operator
route (to run ironbgp) and a contributor route (to change it), and assumes
no networking background.

**New to routing?** Start with
[What ironbgp does, in plain language](start/index.md). It assumes no
networking background. Then read the [BGP chapter](bgp/index.md) and
[A route's lifecycle](how/route-lifecycle.md). Unfamiliar words link to the
[glossary](glossary.md).

**Know BGP already?** Go straight to the reference:

| I want… | Page |
|---|---|
| A command | [Command cheat sheet](commands/index.md) |
| The gRPC API | [Management API reference](gen/api.md) (rendered) and [worked examples](dev/api.md) |
| RFC compliance, clause by clause | [RFC compliance](gen/rfc/index.md) (rendered) |
| Configuration and operations | [Operator's guide](operator-guide.md), then [Deploying ironbgp](deploy/index.md) |
| Measured performance | [Performance and comparisons](performance/index.md) |
| How the crates fit together | [How ironbgp works](how/index.md) |

Every chapter opens with a **You'll need to know** line listing what to read
first. Pages that are still outlines say so at the top.

## Maintainers: coming back after a while?

1. Read the [changelog fragments](https://github.com/dbrucknr/ironbgp/tree/main/changelog.d)
   added since you left (newest names sort last), then
   [`CHANGELOG.md`](https://github.com/dbrucknr/ironbgp/blob/main/CHANGELOG.md)
   for anything already collected.
2. Check the [current assessment](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md#current-assessment)
   and the blocking gates in `PRODUCTION_READINESS.md`.
3. Skim the newest ADRs at the end of
   [`DECISIONS.md`](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md).
4. Look at open issues and pull requests:

   ```sh
   gh issue list --state open
   gh pr list --state open
   ```

5. Run `just ci` once to warm the build and confirm your toolchain still works.

## Where to go next

| I want to… | Page |
|---|---|
| Run one test, or the same lint CI runs | [Build and test](commands/build-test.md), [Lint](commands/lint.md) |
| Run the Docker end-to-end suite | [End-to-end tests](commands/e2e.md) |
| Measure performance | [Benchmarks and harnesses](commands/benchmarks.md) |
| Start the daemon and talk to it | [Starting the daemon](dev/daemon.md), [Running the daemon and CLI](commands/daemon-cli.md) |
| Open and land a pull request | [Maintainer workflow](workflow.md) |
| Find which crate does what | [Crate map](how/crates.md) |
| Find decisions, readiness, RFC status | [Where things live](catch-up/where-things-live.md) |

## Rules that apply to every change

- Read [`ENGINEERING_PRINCIPLES.md`](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md)
  and [`AGENTS.md`](https://github.com/dbrucknr/ironbgp/blob/main/AGENTS.md)
  before planning a change. Protocol behaviour is implemented and tested from a
  fresh read of the RFC text, not from memory.
- Changelog entries go in `changelog.d/`, never directly in `CHANGELOG.md`.
- The repository is public. Keep host names, user names, local paths and
  details of any deployment out of code, docs, results and commit messages.
