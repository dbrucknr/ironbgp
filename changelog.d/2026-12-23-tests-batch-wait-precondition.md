## 2026-12-23 (tests: batch latency tests that depended on the scheduler)

Four tests of what a single change waits for during a batch need a change to queue behind a batch hold.
Whether one did was up to the scheduler, and on a busy CI runner none did (run 51418102869). They now
make the run again, from nothing, until one has, at most 20 times. Every run is judged, so a change that
waits for too long still fails the test at once.
