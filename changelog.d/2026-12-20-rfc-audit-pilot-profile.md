## 2026-12-20 (docs: RFC audit of the pilot profile)

`RFC_AUDIT.md` gains a clause-by-clause pass over every claimed RFC on the path the pilot
uses: an origination-only speaker with one eBGP session, IPv4 and IPv6 unicast, Graceful
Restart with `retain`, ROUTE-REFRESH and NOTIFICATIONs. It covers RFC 4271 §5, §5.1.2–§5.1.3,
§9.2 and §9.4, RFC 7606 §5–§7, RFC 5492, 6793, 2918, 7313, 4486, 9003, 8538, 4760, 8654,
1997, 7999, 6608 and RFC 4724 §2–§4, each RFC text and its errata read fresh. Four gaps: path
attributes are not sent in ascending type order (RFC 4271 §5 SHOULD); an originated IPv4 next
hop is checked only for 0.0.0.0, so multicast, broadcast, loopback and 240/4 are accepted
where IPv6 refuses their equivalents (RFC 4271 §6.3); `crates/ironbgpd/RFC.md` still marks
the pre-RFC 7606 missing-attribute NOTIFICATION as met; and both crates' `RFC.md` cite test
names that do not exist. Three items need investigation: over-long capability values are
accepted, NO_EXPORT stops originated and policy-tagged routes toward eBGP, and the carried-over
RFC 6793 flags question. Audit only; no code changed. The roadmap records the pass.
