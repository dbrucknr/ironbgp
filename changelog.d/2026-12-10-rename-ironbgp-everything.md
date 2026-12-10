## 2026-12-10 (all: no reference to the previous name remains — ADR-081, stage 3)

The last of the three stages in ADR-081. Nothing was deployed or released under the
previous name, so the owner decided the repository keeps no reference to it: the book,
READMEs, crate documentation, ADRs, the changelog and its fragments, results files,
plans, code comments, test names and fixtures all say `ironbgp`. ADR-081 describes the
name clash without naming the other project. The logo is `ironbgp.png`.

What an existing user must change:

- **FIB journal.** Its header is `ironbgp-fib-journal 1`. A journal written before
  this change is refused as "not a route journal", so `ironbgpd` does not start with
  one: delete it (by default `<config file>.fib-journal`). A test pins the header.
- **Originated-route store.** Its header is `IRONBGP-ORIG` and version 1 (14 bytes,
  was 8). A store written before this change is read as damaged: it is moved aside to
  `<path>.corrupt`, a new one is started, and that start has F = 0. A test pins the
  header.
- **Lab variables and names.** The lab's environment variables are `IRONBGP_LAB_*`,
  `IRONBGP_XRD_*` and `IRONBGP_OBS_*` (and the survey knobs `IRONBGP_SURVEY_N`,
  `IRONBGP_GROWING_N`, `IRONBGP_ENVELOPE_*`, `IRONBGP_281_*`). Containerlab labs,
  containers and networks are `ironbgp-*` (`clab-ironbgp-frr-block-router`), run
  names `ironbgp-lab-<time>-<pid>`, the lab exporter's metrics `ironbgp_lab_*`, the
  Grafana dashboard UIDs `ironbgp-observe` and `ironbgp-observe-flow`, and the lab
  routers' route-maps and route-policies `IRONBGP-IN-V4`, `IRONBGP-OUT` and so on.
- **Just.** The recipe that runs the CLI against the dev daemon is `just ironbgp …`.
- **Client library.** `ironbgp-client` no longer has a deprecated alias of
  `IronbgpClient` under the previous name; use `IronbgpClient`.
