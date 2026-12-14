## 2026-12-14 (ironbgp-lab: a route-by-route judge on the FRR lab — issue #287)

The labs judged ironbgpd by route counts or by whether a block stopped
traffic; a count hides a missing route offset by an extra one, a wrong
community, or a route left behind after a flip. `lab/frr-judge` and
`ironbgp-lab judge` (`just lab-judge`) judge every route, per address family,
in normal operation and in edge cases.

The driver feeds ironbgpd through its API and writes a ledger of every
request with its time; folded, last request wins, it is the expected state,
with the eBGP route derived from RFC 4271 (§5.1.2, §5.1.3, §5.1.5). The
router's truth comes from FRR's own table and from a capture of the session
decoded by tshark. Verdicts: exact set and attributes in the router and on the
wire, last request wins, latency per request (a generous correctness bound,
not a performance figure), churn (duplicates per RFC 4271 §9.2, unrequested
withdraw and re-announce, excess changes), refusal by the router's policy, and
the number of sessions. Thirteen scenarios: low pressure, IPv4-only and
IPv6-only, refusal, overlapping prefixes, rapid flips across MRAI, batch
boundaries, a controller disconnecting mid-batch, export policy turning to
reject and back, a session reset, ironbgpd restarts (SIGTERM, SIGKILL), and a
load with bursts and a soak.

Negative controls (`just lab-judge-controls`): the driver dropping, altering
or delaying every request for every Nth prefix, and ironbgpd sending duplicate
UPDATEs, must each fail its named verdict in both families. The duplicate
control uses a new Cargo feature, `lab-mutants` (ironbgpd, ironbgp-session),
which no default, e2e or published build enables; the Dockerfile takes
`CARGO_FEATURES` for it.
