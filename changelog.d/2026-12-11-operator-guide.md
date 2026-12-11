## 2026-12-11 (docs: one operator's guide, and documentation that contradicted the code)

The handbook has a new chapter, [Operator's guide](docs/src/operator-guide.md),
linked from the README and the handbook's front page. It takes a network
engineer who has never seen ironbgp from an empty host to a running, monitored
`ironbgpd` announcing routes to a router: install, users and directories, a
complete annotated configuration for the API-driven origination profile with
`fib_install = false` (and why), security, a systemd unit, verification at the
router, the API a controller uses (batches, paging, the reconcile loop,
`CompleteReplay`), metrics and alerts, backup and restore, restarts, upgrades,
troubleshooting and known limits. Its procedure was run against FRR 10.7.1.

Its TOML examples, and those of `docs/src/deploy/configuration.md`, are now
loaded by `every_example_configuration_in_the_repository_loads`.

Corrected where the documentation disagreed with the code:

- `docs/src/deploy/configuration.md` said `ironbgpd check` accepts an unknown
  key in `[[peers]]`; every table refuses one since #438.
- The container image has no `:latest` tag; pushes to `main` publish `:main`
  and `:sha-<commit>` (`docs/src/commands/daemon-cli.md`, the Compose example
  in `docs/src/topologies/index.md`, the comment in `publish.yml`).
- `crates/ironbgpd/README.md` gave `[[peers]] address` and `AddPeer`'s address
  as IPv4 only (IPv6 is accepted), and said no task is restarted and there is
  no restart counter (a peer's session task is replaced, ADR-032, and counted
  in `ironbgpd_task_restarts_total`).
- The `md5_password` rustdoc in `config.rs` said keys apply to outbound
  connections only; they are installed on the listener too (#66, closed).
- `docs/src/deploy/index.md` did not say that the only release, v0.1.0,
  predates the rename.
