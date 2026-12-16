## 2026-12-16 (ironbgp-lab judge: tests for the survivors of cargo-mutants — issue #617)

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
copy of it. One judge defect was found and reported, not changed here: a
flushing OPEN that begins the next session is not credited when it also
dates the old session's end (fails safe).
