## 2026-12-06 (lab: live observability stack — `lab/observe`)

A containerlab topology that runs the cEOS block lab with Prometheus,
Grafana and gnmic beside it, so a scenario can be watched on one timeline and
kept afterwards. pathvectord is scraped every second (no daemon change); a
small sidecar reads its per-thread CPU, RSS and BGP socket queues from `/proc`
and `ss`, and the same for the router's EOS agents; a wrapper around the
probe sink turns the probe stream into block and unblock latency histograms;
and the router pushes BGP session state and prefix counts over gNMI ON_CHANGE
(agents' CPU and memory as 1 s SAMPLE) into Prometheus by remote write, with
the router's timestamps. A provisioned dashboard, `burst.py` to load routes
and run block/unblock bursts, and `export.sh` to snapshot a run. All images
pinned by digest; UIs on 127.0.0.1 only; lab-only credentials.

`lab/common/hosts/probe.py send` takes `--history K`. With it, each datagram
carries the send times of the last K ticks, so a sink learns when a lost
probe was sent. The option is off by default, and existing log parsers ignore
the extra field.
