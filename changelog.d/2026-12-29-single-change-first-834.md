## 2026-12-29 (ironbgpd: a single change takes the room it finds — issue #834)

A route originated or withdrawn by a call of its own goes ahead of a backlog (ADR-082). But the pump ran first, so with room
in the session's queue the backlog got it, and the change went with the next room. Now it is put ahead before anything is
sent, as urgent changes are. Only the sessions the change is for are pumped.
