## 2026-12-29 (tests: the system model knows the Partial bit)

The system model did not know the Partial bit (RFC 4271 §5), so it took a route whose OTC changed from one we attached to one
the peer sent for the same route. `ironbgpd` rightly sends that change (ADR-119), and a random case on CI in which it waited
for a `send_rate_limit` failed. The model now keeps the bit and checks it on every route a peer is sent. No change to the daemon.
