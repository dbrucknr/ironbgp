## 2026-12-16 (ironbgp-lab judge: a refused peer corrected, judged at the receiving router — issues #164, #283)

#164 made the per-peer session retry after a refused OPEN (ADR-023's
`IdleHoldTimer`), with a regression test inside the daemon. The new
`corrected-peer` scenario shows it from the router: the router's OPEN claims
the wrong AS (`local-as 64511`), so ironbgpd refuses it (RFC 4271 §6.2, Bad
Peer AS); the router is corrected, and ironbgpd is neither restarted nor
reconfigured. The router is passive, so only ironbgpd's own retry can bring
the session back. `judge.corrected_peer.refused` requires refused retries
while the router is wrong; `judge.corrected_peer.recovered` requires a session after the correction within a 180 s window
(three times ADR-023's longest hold), and exactly the desired table at the
router; its detail records the retry's pace and the time to recovery.

Control `no-retry`: a new `lab-mutants` mutant, `stop-restarts:K`
(`crates/ironbgp-session/src/lab_mutant.rs`), once a session has been
Established, arms the next K automatic restarts and no later one; with K = 3 they are
all refused while the router is wrong, the corrected router is never
dialled again, and `.recovered` fails. The verdict has unit tests with five code
mutants, each caught.
