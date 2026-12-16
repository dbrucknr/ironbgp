## 2026-12-16 (ironbgp-lab judge: host loss, judged at the receiving router, with the recovery timeline — issue #283)

The restart scenarios killed ironbgpd's process. Its kernel then closes the
connection, so the router learns of the restart at once, and the restart
marker lived in the container's own filesystem. A lost host closes nothing
and takes its filesystem with it. The new `host-loss` scenario takes the
host away: the speaker's side of the link is silenced, its container is
destroyed for the hold time plus 15 s, and a new container comes up in the
same network namespace, now held by a node of its own (`netns`), with the
same state directory, now a directory of the run on the lab's host
(`speaker-state/`). The router detects the loss by its Hold Timer. The
controller reconciles the new instance from its own desired set.

- `judge.host_loss`: the loss was silent (no BGP message, FIN or RST from
  the speaker while it was down; afterwards only a RST on an old
  connection) and the container was replaced. The capture's FIN and RST
  pass now records the sender (`wire::speaker_closes`).
- `judge.recovery`: the recovery timeline at the receiver (#283): loss
  detected, routes retained or flushed, path and peer back, ironbgpd
  started, the next dial, Established, the desired table installed at the
  router, each interval labelled by its cause. It fails only when a
  milestone is missing or out of order: no maximum is set yet.
- Controls, in the Graceful Restart sweep: `host-loss-fresh-state` (a new,
  empty state directory: the new instance cannot tell it restarted, R = 0
  where RFC 4724 §4.1 requires R = 1; fails `judge.gr.open`) and
  `host-loss-noisy` (destroyed without silencing first; fails
  `judge.host_loss`).

Unit tests with hand-made timelines cover each verdict, with seven code
mutants of the new logic, each caught.
