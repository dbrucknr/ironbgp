# Graceful Restart and End-of-RIB

> **You'll need to know:** [Sessions and UPDATEs](sessions-and-updates.md), and
> the glossary entries for [Graceful Restart](../glossary.md#graceful-restart)
> and [End-of-RIB](../glossary.md#end-of-rib).

> **Stub:** this page is an outline; see the PR's stub list.

When a BGP speaker restarts, its peers would normally forget every route it sent
and traffic would stop. [Graceful Restart](../glossary.md#graceful-restart) lets
a peer keep using those routes for a while, marked stale, until the speaker is
back and has sent them again. [End-of-RIB](../glossary.md#end-of-rib) is the
message that says "that was everything".

- Outline: why pathvectord's originated routes are *not* carried across its own
  restart by Graceful Restart alone, and what the controller must do instead.

## How it works

- Outline: the capability's Restart Time; the R bit ("I have restarted, don't
  wait for my End-of-RIB"); the per-family F bit ("I kept forwarding"); the N bit
  and Hard Reset (RFC 8538); what the receiving peer does with stale routes.
- Outline, pathvectord: `graceful_restart_time`, `restarting` (R bit),
  `shutdown_mode` (`withdraw` or `retain`), `replay_timeout` and
  `CompleteReplay`, the opt-in `forwarding_state_after_restart` (ADR-027), and the
  opt-in `forwarding_state_after_crash` with its originated-route store (ADR-073).
  Link [crates/pathvectord/PERSISTENCE.md, Graceful Restart does not preserve originated routes](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md#graceful-restart-does-not-preserve-originated-routes),
  [Setting the F bit after a planned restart](https://github.com/dbrucknr/pathvector/blob/main/crates/pathvectord/PERSISTENCE.md#setting-the-f-bit-after-a-planned-restart-opt-in)
  and [ADR-027](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-027--opt-in-forwarding-state-bit-after-a-planned-restart).

## The precise rules

Already verified against the RFC text, to be expanded:

- RFC 4724 §2: End-of-RIB is "An UPDATE message with no reachable Network Layer
  Reachability Information (NLRI) and empty withdrawn NLRI". For IPv4 unicast it
  is "an UPDATE message with the minimum length"; for any other family "an UPDATE
  message that contains only the MP_UNREACH_NLRI attribute … with no withdrawn
  routes for that <AFI, SAFI>".
- RFC 4724 §3: capability code 64. The R bit, when set, means "the BGP speaker
  has restarted, and its peer MUST NOT wait for the End-of-RIB marker from the
  speaker before advertising routing information to the speaker." The F bit
  "indicates that the forwarding state has been preserved". A capability with no
  <AFI, SAFI> means the sender cannot preserve forwarding state but supports the
  Receiving Speaker procedures. More than one instance: the receiver "MUST
  ignore all but the last instance".
- RFC 4724 §4.1 (Restarting Speaker): sets R; F "can be set only if the
  forwarding state has indeed been preserved"; defers selection until End-of-RIB
  from its peers or the Selection_Deferral_Timer; one way to restrict Graceful
  Restart to planned restarts is "to set the Forwarding State bit to 1 after a
  planned restart, and to 0 in all other cases."
- RFC 4724 §4.2 (Receiving Speaker): on session loss it "MUST retain the routes
  … and MUST mark them as stale"; deletes them if the session is not back within
  the Restart Time; on re-establishment, if F is not set for a family (or the
  family or capability is missing) it "MUST immediately remove all the stale
  routes"; it removes routes still stale when End-of-RIB arrives.
- RFC 8538 §2–§4: the N bit (second bit of Restart Flags) signals Graceful
  Restart support for NOTIFICATION messages; with N exchanged, a NOTIFICATION
  other than a Cease/Hard Reset invokes the receiving-speaker rules, and a Hard
  Reset fully terminates the session. RFC 8538 §4.1 limits RFC 4724's "previously
  marked as stale MUST be deleted" rule to sessions where N was not exchanged.
