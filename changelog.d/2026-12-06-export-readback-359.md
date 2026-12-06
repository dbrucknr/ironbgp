## 2026-12-06 (pathvectord: per-peer export readback, #359)

New read-only RPC `OriginationService.GetExportStatus` (ADR-065), feature
`FEATURE_EXPORT_STATUS`. For one peer and 1 to 1,024 prefixes of either family
it answers, per prefix, two separate things. *Eligibility*: whether the peer is
to hold the selected route now, and if not, why (export policy, an `EXACT` next
hop the peer would not be sent, no selected route, the peer's own address, no
`local_ipv6`, reflection or split horizon, the family not negotiated).
*Delivery*: `PENDING` (no session, or selection deferred), `QUEUED` (in the MRAI
hold, the coalescing buffer, the outbound queue or ahead of a table walk, with
whether it will be announced or withdrawn), `SENT`, or `NOT_ADVERTISED`. `SENT`
means handed to the session's outgoing queue; BGP acknowledges no UPDATE, so
receipt and installation are checked at the receiving router.

Each answer carries its scope: the daemon instance, the peer's export
configuration generation and session generation, and each family's End-of-RIB
status (including waiting for `CompleteReplay` or its barrier). A caller can
pin the generations and gets `FAILED_PRECONDITION` once they change; a change
between the request's holds of the state lock gives `ABORTED`. A request is
read at most 256 prefixes or 2 ms per hold.

Every status is computed by the code that decides what is sent: the export
decision of `propagate_prefix` is now a pure verdict that both the send path
and the readback call, and End-of-RIB readiness is one function the pump and
the readback share. `pathvector-client` gains `get_export_status`. ADR-018 is
now fully implemented.
