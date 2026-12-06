# Restart and persistence

> **You'll need to know:** [Graceful Restart](../glossary.md#graceful-restart), [origination](../glossary.md#origination), [controller](../glossary.md#controller).

> **Stub:** this page is an outline of what it will cover. Until it is written, the sources below are authoritative.

**In short.** What a pathvectord restart keeps, what it loses, and how a controller and the peers are kept consistent across it.

## How it works (planned)

- The persistence matrix: dynamic peers and stored policy survive, originated routes do not.
- The sidecar and its backup and restore (`pathvectord sidecar …`).
- The replay hold (`replay_timeout`, `CompleteReplay`) and reconciling originated routes.
- Graceful Restart from pathvectord's side, the F bit after a planned restart (ADR-027) and `shutdown_mode`.
- Restart tests: `crates/pathvectord/tests/restart.rs` and `reconcile.rs`.

## Sources

- [crates/pathvectord/PERSISTENCE.md](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md)
- [DECISIONS.md (ADR-019, ADR-027)](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md)
