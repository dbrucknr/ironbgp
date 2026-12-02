## 2026-12-02 (pathvectord tests, CI: IPv6 port race in supervision tests; e2e job time limit)

Three supervision tests held a port on IPv6 by taking one the system had
chosen free on IPv4 and binding `[::]` to the same number. Another test can
hold that number on IPv6, and the bind then failed with `Address already in
use` (`a_port_taken_before_the_daemon_binds_it_is_replaced`, MSRV job on
#326). An IPv6-only port is now chosen by the system on IPv6
(`taken_v6_port`), and a port held on both families is chosen again when its
IPv6 bind fails (`taken_dual_port`).

The End-to-end (Docker) job's limit goes from 20 to 30 minutes. A change to
`Cargo.lock` invalidates the cached dependency layer of the `pathvectord`
image, which then builds in about 11.5 minutes instead of 6; on #326 every
e2e test passed, but the job was cancelled 31 seconds past the limit.
