## 2026-12-19 (docs: production-readiness statuses that had fallen behind their issues)

`PRODUCTION_READINESS.md` described finished work as open. Each status was checked against its
issue and evidence:

- **PR-7:** the gate before a pilot uses `forwarding_state_after_crash = "replay"` has passed, at a
  virtual router (XRd vRouter) only (#569, #586). Keeping originated routes at the router across a
  restart is described as opt-in (#282).
- **PR-6:** #281 is closed, and supervision and readiness (#235) are implemented.
- **PR-1, PR-3, PR-11** and one interoperability note: #421, #233, #101 and #361 are closed.

No gate was closed. `CONTRIBUTING.md` no longer counts the end-to-end tests, and two broken in-page
links in `crates/ironbgpd/README.md` work again.
