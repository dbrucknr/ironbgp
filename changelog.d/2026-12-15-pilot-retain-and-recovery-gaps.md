## Pilot: planned restarts keep blocks, and recovery gaps are an accepted risk

- PILOT_RUNBOOK now recommends `shutdown_mode = "retain"` for the pilot, so a planned restart no longer lifts every block, and says when to use `"withdraw"`: when the intent is to stop blocking. Its example configuration uses `"retain"`.
- PILOT_RUNBOOK and PRODUCTION_READINESS record the owner's acceptance that blocks can lapse while a single-peer session recovers. Each drill records the recovery timeline by cause, and a bounded retry policy is built only if a drill shows retries caused or lengthened a lapse.
