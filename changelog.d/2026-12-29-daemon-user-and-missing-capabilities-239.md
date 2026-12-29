## 2026-12-29 (ironbgpd, e2e, labs: missing capabilities, and no more root — part of issue #239)

ironbgpd now warns when it starts, at the default log level, if its configuration needs a capability that it does not
hold: `CAP_NET_ADMIN` with `fib_install = true`, or `CAP_NET_BIND_SERVICE` for a `bgp_port` that is privileged on the
host. Before, a container without `NET_ADMIN`, or one that lost it to `no-new-privileges`, said nothing until the
first route failed to install.

The deploy guide's fallback of running as root with other capabilities dropped did not work with the configuration in
`/etc/ironbgpd`, which that root cannot open. The guide now says where to put it.

The e2e harnesses and the labs ran the daemon as root. They now run it as the image's own user: the harnesses make its
configuration readable and change routes with `docker exec --user=0:0`, and the labs' entrypoints set up the
interfaces as root and start the daemon with `setpriv`. A test fails if a harness names another user.
