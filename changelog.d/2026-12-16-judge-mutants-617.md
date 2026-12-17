## 2026-12-16 (ironbgp-lab judge: a flushing OPEN that dates a session's end, and tests for the survivors of cargo-mutants — issue #617)

cargo-mutants on the judge's verdict files (`checks`, `wire`, `recovery`,
`model`, `corrected`, `rib`) left 210 mutants that no test caught. Each was
triaged: a gap in what a verdict decides, a gap in the decoder's handling of
malformed input, or equivalent or harmless (message text, a detail count,
an example limit, or an equality between two independently measured times).
The first two kinds now have tests, each deriving its expected outcome from
the verdict's meaning in `lab/frr-judge/README.md` or from the RFC clause
(RFC 4271 §4.1, §4.4, §6.5; RFC 4724 §2, §4.2; RFC 2545 §3; RFC 2918 §4;
RFC 1997; RFC 8654), never from what the code returns. Among them: the
router's own UPDATEs, End-of-RIB markers, ROUTE-REFRESH requests and
refused connections are never credited to the speaker; a zero Hold Time
runs no Hold Timer; the speaker's Hold Timer allows a crossing each way and
no more; the first of End-of-RIB and a flushing OPEN removes a stale route;
a new session sends the state in force, not the history; `split_update`'s
pieces are whole UPDATEs of at most 4,096 octets that say the same (a
seeded property test), with exact fits and cut attribute headers; and
February dates parse. `judge()` now uses `first_opens` instead of a second
copy of it. Fixed, found by this triage: when no close was captured, the old
session's end is dated by the next session's start, and that start can be
the speaker's OPEN itself. If that OPEN had the Forwarding State bit clear,
the judge did not credit it with removing the stale routes, though RFC 4724
§4.2 has them removed "immediately" then. It credited a later End-of-RIB
instead, or nothing. The error failed safe: a false failure, or a later time
with the wrong `by`, never a false pass. That OPEN now counts. An End-of-RIB
must still come strictly after the end, so one the old session sent at the
instant of its close is not credited.
