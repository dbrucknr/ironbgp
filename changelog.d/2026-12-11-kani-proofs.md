## 2026-12-11 (ironbgp-types, ironbgp-session: Kani proofs of prefix arithmetic, NLRI, AS width and attribute headers — ADR-086)

Six Kani harnesses, behind `#[cfg(kani)]`, prove the following for every input in their
bounds:

- `Nlri` length validation, masking, containment, overlap, and the default and host
  routes, for IPv4 and IPv6.
- IPv4 NLRI decoding and encoding over every buffer of up to six octets (RFC 4271 §4.3).
- One-AS `AS_PATH` segments at both session widths, `AS_TRANS` included (RFC 6793
  §4.2.2).
- The flags and length field of the attribute header for every flags octet, either side
  of the one-octet length limit (RFC 4271 §4.3, §5).

Expected values come from the RFC text, not the code. `just kani` runs them in about two
minutes, and so does CI's new Kani job, with Kani pinned to 0.68.0. Each proof fails on a
mutant of the code it covers. Three of those mutants pass every test in their crates: a
`contains` that is wrong only for `/1` prefixes, an NLRI decoder that keeps trailing
bits, and Extended Length used only above 256 octets (TESTING.md, "Kani proofs").
