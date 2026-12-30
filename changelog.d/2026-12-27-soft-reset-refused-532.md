## 2026-12-27 (ironbgpd: `SoftReset` for a session that takes no commands is refused — issue #532)

`SoftReset` waited, without limit, for room in the session's command queue, and kept its place
among the management requests meanwhile. If a session had stopped taking commands, 16 such calls
kept every other change out (`AddPeer`, `RemovePeer`, policies). Blocks and their withdrawals have
places of their own and were not affected.

It is now refused at once with `ABORTED`, which from this API always means that nothing was
applied and the call can be sent again after a pause. A session's queue is full only until its
task next runs, unless a defect keeps it from running.
