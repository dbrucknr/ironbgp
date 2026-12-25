## Docs: where the time goes when originating and sending 2.9M routes (#509, #706)

A CPU profile by stage, in `docs/src/performance/origination.md`. The daemon's own
work on one core sets the time, not the receiving peer. ADR-101 records the send
cost that remains from its index (7–9 %) as accepted.
