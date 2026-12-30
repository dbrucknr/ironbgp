## 2026-12-20 (ironbgp-lab judge: the restart cases of `lab/xrd-restart` become judge scenarios; the lab is removed)

`lab/xrd-restart` (#283) was a second restart harness, XRd only, beside the
judge's `--graceful-restart` scenarios. Its cases the judge lacked are now
judge scenarios that run on FRR, XRd and vJunos, with `--graceful-restart`
only (`--scenario restarts`; `all` leaves them out):

- `withdraw-stop`: SIGTERM with `shutdown_mode = "withdraw"`. The router must
  remove the routes at the stop: a Hard Reset (RFC 8538 §3.2), or a Cease
  without "N" (RFC 4724 §4; ADR-026).
- `retain-no-f`: `restart` without `forwarding_state_after_crash`. The router
  keeps the routes stale while the speaker is down, then removes them at the
  new OPEN, whose F bit must be 0 (RFC 4724 §4.1, §4.2).
- `slow-replay`: SIGKILL, then a replay paced past `replay_timeout`. The
  timeout starts the session with F = 0 (ADR-073's amendment), the late
  `CompleteReplay` answers `TIMED_OUT`, and End-of-RIB comes only after it
  (ADR-062).

The judge's model of the F bit now follows the scenario's configuration
(`checks::Gr::replay_f`), and a `withdraw` stop is a reset the router does
not retain (`Reset::SpeakerWithdraw`). New negative controls, in
`just lab-judge-controls --graceful-restart`: `gr-retain-stop` (fails
`judge.gr.retained`), `gr-unexpected-f` (fails `judge.gr.open`) and
`no-complete-replay` under `slow-replay` (fails `judge.gr.eor`). Each passed,
and each control failed only its named verdict, against FRR 10.7.1.

Large tables, which `lab/xrd-restart` ran: `--restart-routes N` sizes the
restart scenarios' table (up to 4,194,304 IPv4 routes), and
`--replay-timeout` sets the speaker's replay timeout. Before each stop the
scenarios now wait until ironbgpd reports the whole table sent
(`GetExportStatus`, every wanted prefix); at 500,000 routes `restart` used to SIGKILL the speaker
part way through its table. The time the judge spends reading the router
during an outage (a new `paused` ledger entry) is no longer counted against
the speaker. At FRR with 500,000 IPv4 and 125,000 IPv6 routes `retain-no-f`
passed, and `restart` failed only `judge.latency.wire.ipv4`: withdrawals
asked for during a new session's first table wait for End-of-RIB (#703).

Removed: `lab/xrd-restart` (`restart.py`, `test_restart.py`, its topology
and router configuration) and `cargo test -p ironbgp-lab --test xrd_restart`.
Its recorded XRd results stay reachable at commit `66dc78f3`, which the
documents that cite them now link to.
