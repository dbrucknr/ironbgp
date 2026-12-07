## 2026-12-06 (docs: three more testing lessons)

`TESTING_LESSONS.md` adds three entries:
- 13: a wall-clock bound in a fairness test failed in CI because of CPU starvation on an async worker, not lock order (#469).
- 14: pump figures came from a debug build (#465, #470).
- 15: a replay barrier missed work queued through other structures, and its first fix added a livelock (#467).
