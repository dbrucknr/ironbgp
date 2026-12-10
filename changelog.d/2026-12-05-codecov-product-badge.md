## 2026-12-05 (ci: coverage badge shows the product; every crate must be classified)

The README's coverage badge showed the whole-workspace total, so test tooling
(`ironbgp-loadtest` at 64%, and `ironbgp-lab` at 39%) pulled it from 96%
to 90% while the daemon and libraries stayed at 97%. `ironbgp-lab`, added
in #442, was also in neither `codecov.yml` path list, so it counted in the total
but in no component. The badge now shows the product component
(`?component=product`), `ironbgp-lab` is listed as tooling, and the new
`scripts/check-codecov-paths.py` (CI test job, `just check-codecov-paths`)
fails when a workspace crate is in neither list or in both. Against `main`
before this change it fails on `ironbgp-lab`.
