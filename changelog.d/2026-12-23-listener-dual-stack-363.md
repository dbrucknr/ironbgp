## 2026-12-23 (ironbgpd: `check` refuses an IPv4 listener on the port of one at `::` — issue #363)

`ironbgpd check` took listeners of different address families as never clashing. On Linux an IPv6
socket without `IPV6_V6ONLY` takes its port on IPv4 too (RFC 3493 §5.3), and that is how the
management, metrics and health listeners are bound: neither the standard library nor Tokio sets the
option on a TCP socket. So `metrics_address = "::"` with `health_port` equal to `metrics_port`
passed the check, and the daemon then ran without metrics, whose bind failed with `EADDRINUSE`. Such
a file is now refused at start as well, since a start runs the same check.

A listener at `::` now overlaps every IPv4 address, and one at an IPv4-mapped address overlaps the
IPv4 address it holds, where IPv6 sockets accept IPv4 on this host. That is read from a new socket,
so it follows `net.ipv6.bindv6only`: with `1` such a pair is still accepted. The BGP listener is
unchanged; it sets the option itself.

Tests: `check_and_the_kernel_agree_on_an_ipv6_wildcard_beside_an_ipv4_listener` (fails on the old
code), `the_kernel_agrees_about_which_listeners_clash` binds every pair of addresses and compares the
outcome with the model, and both settings are covered in `validation::tests`.
