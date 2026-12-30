## 2026-12-23 (headtohead: reference scenarios, differential testing against BIRD, FRR and GoBGP — part of #669)

`headtohead --mode reference` (`just headtohead-reference`) sends the same scripted BGP events to
ironbgpd, BIRD 3.4.1, FRR 10.7.1 and GoBGP 4.12.0 and compares what each sends on, read from the
wire at a receiver, with the outcome the RFCs fix. The scenarios are RFC 4271 §9.1.2.2's
tie-breakers one at a time, withdrawal and fallback, a peer flap, export policy that rewrites
communities, and RFC 7606's reactions to malformed attributes, in IPv4 and IPv6. Every expectation
quotes the RFC text it comes from. Eight negative controls run with every run, and a scenario that
observed nothing fails. No daemon code changes. Results, settings and limits are in
`tools/ironbgp-loadtest/HEADTOHEAD.md`.
