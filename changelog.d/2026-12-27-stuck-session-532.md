## 2026-12-27 (ironbgpd: a session that takes no commands holds up no other peer — issue #532, items 2 and 3)

The command processor, the event loop and the BGP listeners each serve every peer, and each waited for
room in one session's command queue (8 commands). A session that had stopped taking commands would
have stopped them: no `AddPeer`, no `CompleteReplay` (which waited with the state lock held), no
routes from any peer, no inbound connections, and no NOTIFICATION to the other peers at shutdown.

No peer is known to be able to cause it: a session takes commands while its peer reads nothing and the
event loop takes nothing, which a new test shows. It would take a defect that keeps a session's task
from ever yielding, so this is a guard, not a fix for something seen.

- A command that finds the queue full waits in a task of its own, in its place in line; no later
  command can overtake it. It is logged at WARN and counted in
  `ironbgpd_session_command_queue_full_total{peer}`.
- An inbound connection that finds it full is closed, as one is while the session is Idle (RFC 4271
  §8.2.2), and counted in `ironbgpd_bgp_inbound_connections_dropped_total{peer}`.
- `RemovePeer` still completes only when the session has ended. Until then the peer is listed, its
  routes stay and `AddPeer` for the address is refused. The issue proposed a timeout after which the
  session counts as dead; its connection could still be up then, so that was not done (ADR-032,
  amended). A stuck peer's removal is now saved at once, so that it holds after a restart.
- The tasks that forward each session's events stay unwatched, as ADR-032 decided: they have no code
  path that can panic.

The tests fill a session's queue, at its real size and at a size of one, and leave it unread. All six
fail without the change. Negative control: `Mutant::PlaceInLineNotTaken`.
