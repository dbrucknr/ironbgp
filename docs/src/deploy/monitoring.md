# Set up monitoring

> **You'll need to know:** what `ironbgpd` reports about itself
> ([Health and monitoring](health.md)).

**In short.** Prometheus collects what `ironbgpd` reports, Grafana draws it, and
Alertmanager sends email when something is wrong.
[`deploy/monitoring`](https://github.com/dbrucknr/ironbgp/tree/main/deploy/monitoring)
starts all three with the dashboards and alert rules loaded. You need a Linux
host with Docker and its Compose plugin.

```text
 ironbgpd ◀── reads every 15 s ── Prometheus ◀── Grafana ◀── you
 /metrics                              │
                                       └── alerts ──▶ Alertmanager ──▶ email
```

`ironbgpd` only answers questions here. It doesn't know that these programs
exist, and nothing in it changes when they stop.

## Start it

**1. Turn metrics on** in `ironbgpd`'s configuration, and restart it:

```toml
[daemon]
metrics_port = 9179   # on 127.0.0.1 only, unless you set metrics_address
```

No router at hand? A [lab](../learn/labs/01-hello-bgp.md) gives you one. From the
repository root:

```bash
cd lab/frr-block
IRONBGP_LAB_SPEAKER_CONF=../common/speaker/ironbgpd-metrics.toml containerlab deploy -t topology.clab.yml
cd ../..
```

**2. Take a copy of the directory.** Your addresses and your email password will be
in it, and don't belong in a Git checkout:

```bash
cp -r deploy/monitoring ~/ironbgp-monitoring
cd ~/ironbgp-monitoring
```

**3. Say where the daemon is**, in `targets.yml`. For a daemon on the same host the
file is right as it is. For the lab:

```bash
echo '- targets: ["clab-ironbgp-frr-block-speaker:9179"]' > targets.yml
```

**4. Start it, and look.**

```bash
docker compose up -d
```

- **<http://127.0.0.1:3000>**: Grafana, on the overview.
- **<http://127.0.0.1:9090/targets>**: whether Prometheus can read the daemon.
- **<http://127.0.0.1:9090/alerts>**: every rule, and which ones fire.
  `AlertingWorks` always does.

They listen on this host only, because none asks for a password. From another
machine, use a tunnel: `ssh -L 3000:127.0.0.1:3000 -L 9090:127.0.0.1:9090 HOST`.

## Read the dashboards

| Dashboard | It answers |
|---|---|
| **ironbgp: overview** | Is anything wrong, and since when? Read the top row first: green means nothing to do. |
| **ironbgp: a block's journey** | A change is slow: at which stage is it waiting? |

The ⓘ of a panel says what it measures and what is normal. **No panel shows whether
a router has put a route in place.** Only the router knows that.

Try it: stop the router (`docker stop clab-ironbgp-frr-block-router` in the lab). Its box under *Sessions*
turns red within 15 seconds or so, and `IronbgpPeerDown` fires after a minute or two.

## Send email

**1. Fill in the example.** Replace every `example.org` name:

```bash
cp alertmanager.example.yml alertmanager.yml
```

**2. Put the password in `smtp-password`**, which only Alertmanager's user (65534)
may read. If your mail server wants none, remove the two `smtp_auth` lines instead.

```bash
install -m 600 /dev/null smtp-password
# put the password in the file, then:
sudo chown 65534 smtp-password
```

**3. Load it, and send yourself a test.** An email should come within a minute, and
one that says it is resolved some five minutes later:

```bash
docker compose restart alertmanager
docker compose exec alertmanager amtool --alertmanager.url=http://127.0.0.1:9093 alert add TestEmail severity=critical
```

Nothing came? `docker compose logs alertmanager` has the mail server's answer.
Alertmanager can also call a webhook or a chat service.

## For a deployment

- **Run it on another host than the daemon.** `ironbgpd` never sends email itself,
  and that is on purpose: a daemon that has died can't say so. Something else has to
  notice the silence. Set `metrics_address` to an address that host can reach,
  and let the firewall admit only that host: `/metrics` has no authentication and names every peer.
- **Notice when the alerting itself dies.** Send `AlertingWorks` to a service that raises an
  alarm when it stops coming. Nothing else tells you that Prometheus or Alertmanager is gone.
- **Mind the disk.** Prometheus keeps a year or 20 GB, whichever comes first
  (`compose.yml`). `docker compose down` keeps what was collected; with
  `--volumes` it is deleted.
- **You already have a Prometheus?** Take `ironbgp-alerts.yml` and the dashboards. The
  scrape job has to be called `ironbgpd`, and the datasource's uid `ironbgp-prometheus`.

## The alerts {#alerts}

CI checks that every metric in
[`ironbgp-alerts.yml`](https://github.com/dbrucknr/ironbgp/blob/main/deploy/monitoring/ironbgp-alerts.yml)
exists, and that every rule fires when it should and not otherwise.

| Severity | Alerts | Why |
|---|---|---|
| `critical` | `IronbgpdUnreachable`, `IronbgpdNotScraped`, `IronbgpdNotReady`, `IronbgpPeerDown`, `IronbgpPeerNotTakingUpdates`, `IronbgpUrgentChangesWaiting`, `IronbgpRoutesRefused` | routes may not be getting out, or nobody can tell |
| `warning` | the others: a session that keeps ending, a degraded or restarted daemon, changes not saved, kernel writes that fail, malformed attributes, lost log lines, … | look at it today |
| `none` | `AlertingWorks` | always firing: see below |

What to expect:

- **A router whose BGP process hangs is noticed late.** Its kernel goes on
  acknowledging what it is sent, so nothing looks wrong until the hold timer
  runs out. With a 90 s hold time and the default `peer_down_after` of 60 s, that is up
  to two and a half minutes. `IronbgpPeerNotTakingUpdates` comes sooner only
  once the router's kernel has stopped acknowledging too.
- **No alert says that a router has put a route in place.** Only the router
  knows that.
- **A Prometheus that has just started** reports, once, some failures from before
  it was there.
- **The thresholds are starting points,** not tested recommendations. With a
  [`send_rate_limit`](send-rate-limit.md#after-you-set-it), raise the 10 minutes of
  `IronbgpBacklogOld` if a full load takes longer than that at the limit.

More queries:
[Useful PromQL queries](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#useful-promql-queries).
