## 2026-12-26 (ironbgp-stress: `limits` no longer fails for faults of its own — part of issue #286)

- An urgent block or unblock that ironbgpd refuses with `ABORTED` is sent again. It was given up, and its route then
  reported as stale. One that fails for any other reason now fails a check of its own, `urgent-requests`, with the
  answer and its causes. That check found issue #793.
- The receiver's table is compared as a copy. The comparison held the lock that the receiver needs for its KEEPALIVEs,
  so from about 38 million routes on, with a Hold Time of 15 s, ironbgpd ended the session, as RFC 4271 §6.5 has it do.
