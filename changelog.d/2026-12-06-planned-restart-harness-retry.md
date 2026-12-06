## 2026-12-06 (pathvectord tests: keep the planned-restart record across a harness port retry — issue #455)

The planned-restart tests in `forwarding_state_after_restart.rs` sometimes
saw F = 0 where they expected F = 1 (about 3% of iterations when the whole
file ran under stress). The daemon removes the planned-restart record before
it binds its listeners, so that a record serves one start or none (ADR-027).
When a concurrent test took a port the harness had chosen, `Site::start`
started the daemon again on other ports, and that second start found no
record and correctly claimed nothing. The daemon was right; the harness's
retry was not invisible to the test.

`Site::start` now keeps a copy of the record (a regular file only, with its
contents, modification time and permissions) before each attempt, and puts
it back after an attempt given up on for a taken port, if the path is then
empty. The failed attempt never opened a session, so this is what an
operator re-running the planned restart would do. Daemon behaviour is
unchanged.

`a_planned_restart_survives_a_harness_port_retry` forces the conflict by
offering a held management port and asserts F = 1; its control,
`a_port_retry_without_the_record_put_back_claims_nothing`, turns the copy
off and sees F = 0.
