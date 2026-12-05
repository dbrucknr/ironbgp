# Supervision, health and shutdown

> **You'll need to know:** [Start here](../start/index.md), [session](../glossary.md#session).

> **Stub:** this page is an outline of what it will cover. Until it is written, the sources below are authoritative.

**In short.** Which tasks the daemon runs, what happens when one fails, what the health endpoints mean, and how a stop is coordinated.

## How it works (planned)

- Failure classes: startup failure, task termination, backend failure; required versus optional subsystems.
- A dead session task is replaced after a backoff (ADR-032).
- `/livez`, `/readyz` and their reason codes (see also [Health and monitoring](../deploy/health.md)).
- The coordinated shutdown: refuse changes, stop events, close sessions with the right NOTIFICATION.

## Sources

- [ARCHITECTURE.md, Supervision and health](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md#supervision-and-health)
- [ARCHITECTURE.md, Shutdown](https://github.com/dbrucknr/pathvector/blob/main/ARCHITECTURE.md#shutdown)
- [DECISIONS.md (ADR-032)](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md)
