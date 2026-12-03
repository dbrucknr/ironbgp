//! Starting the daemon on ports it has to bind itself.
//!
//! The harness cannot hand `pathvectord` a bound socket, only a port number. It
//! holds each port until just before the daemon starts, so that nothing the
//! harness binds can be given one. Something else on the host can still take a
//! port in between. Before the workload begins, an attempt in which the daemon
//! reports that is made again on new ports. Every other failure stands, and so
//! does anything after the workload has started.

use std::{fmt, net::TcpListener};

use super::topology::Ports;

/// Attempts at the first start.
pub const ATTEMPTS: u32 = 3;

/// The daemon's ports, bound so that nothing else is given them. Drop it only
/// to hand them to the daemon.
#[derive(Debug)]
pub struct Reservation {
    pub ports: Ports,
    /// In the order bgp, grpc, metrics, health. Only held, except by the
    /// tests' stand-in for the daemon.
    #[cfg_attr(not(test), allow(dead_code))]
    held: Vec<TcpListener>,
}

fn hold(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("0.0.0.0", port))
}

impl Reservation {
    /// Four distinct free ports.
    ///
    /// # Errors
    ///
    /// If no port can be bound.
    pub fn new() -> Result<Self, String> {
        let held: Vec<TcpListener> = (0..4)
            .map(|_| hold(0))
            .collect::<Result<_, _>>()
            .map_err(|e| format!("reserving ports: {e}"))?;
        let port = |i: usize| {
            held[i]
                .local_addr()
                .map(|a| a.port())
                .map_err(|e| format!("reserving ports: {e}"))
        };
        let ports = Ports {
            bgp: port(0)?,
            grpc: port(1)?,
            metrics: port(2)?,
            health: port(3)?,
        };
        Ok(Self { ports, held })
    }

    /// The same ports again, while no daemon has them.
    ///
    /// # Errors
    ///
    /// If one of them has been taken.
    pub fn of(ports: Ports) -> std::io::Result<Self> {
        let held = [ports.bgp, ports.grpc, ports.metrics, ports.health]
            .into_iter()
            .map(hold)
            .collect::<Result<_, _>>()?;
        Ok(Self { ports, held })
    }
}

/// A port the daemon says another socket had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Collision {
    /// The configuration key.
    pub key: &'static str,
    pub port: u16,
}

impl fmt::Display for Collision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pathvectord could not bind {} {}: address already in use",
            self.key, self.port
        )
    }
}

/// Whether `line` gives `port` as a listener's: in an address, or by number.
fn names(line: &str, port: u16) -> bool {
    [":", "port=", "on port "].into_iter().any(|before| {
        let needle = format!("{before}{port}");
        line.match_indices(&needle)
            .any(|(at, n)| !line[at + n.len()..].starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// The first of `ports` that the daemon's log says was already taken. Only
/// its own report counts: a daemon that fails without saying so is a failure.
#[must_use]
pub fn collision(log: &str, ports: Ports) -> Option<Collision> {
    log.lines()
        .filter(|line| line.contains("Address already in use"))
        .find_map(|line| {
            [
                ("bgp_port", ports.bgp),
                ("grpc_port", ports.grpc),
                ("metrics_port", ports.metrics),
                ("health_port", ports.health),
            ]
            .into_iter()
            .find(|&(_, port)| names(line, port))
            .map(|(key, port)| Collision { key, port })
        })
}

/// What [`start`] drives, apart from the daemon so that the rule can be
/// tested without one.
pub(crate) trait Launch {
    /// Gives up the reservation of the ports the next [`Launch::launch`] is
    /// given, immediately before it. The daemon can only bind a port that is
    /// free, so it is released; a stand-in that binds in this process can
    /// keep the sockets instead, with no moment at which another process can
    /// take one.
    fn hand_over(&mut self, reserved: Option<Reservation>) {
        drop(reserved);
    }
    /// Starts the daemon on `ports` and waits for it to be ready.
    async fn launch(&mut self, ports: Ports) -> Result<(), String>;
    /// What this attempt has logged.
    fn daemon_log(&self) -> String;
    /// Stops this attempt and keeps its log aside; returns where.
    async fn discard(&mut self, attempt: u32) -> Result<String, String>;
    /// Something to record in the run's evidence.
    fn note(&mut self, message: String);
}

/// Hands the reserved ports to the daemon. With `retry`, meaning that the
/// workload has not started, a collision the daemon reports is tried again on
/// new ports, [`ATTEMPTS`] times in all, whether or not the daemon came up
/// without that listener.
///
/// # Errors
///
/// What the daemon's start failed with, naming the collision if there was one.
pub(crate) async fn start<L: Launch>(
    launcher: &mut L,
    mut reserved: Option<Reservation>,
    mut ports: Ports,
    retry: bool,
) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        // The handoff: released immediately before the daemon is started.
        launcher.hand_over(reserved.take());
        let ready = launcher.launch(ports).await;
        let Some(found) = collision(&launcher.daemon_log(), ports) else {
            return ready;
        };
        if !retry {
            launcher.note(format!("{found}; not retried, the workload had started"));
            return ready.map_err(|e| format!("{e}; {found}"));
        }
        let kept = launcher.discard(attempt).await?;
        launcher.note(format!(
            "setup attempt {attempt} of {ATTEMPTS}: {found}; daemon stopped, its log kept as {kept}"
        ));
        if attempt == ATTEMPTS {
            return Err(format!("{found}, in each of {ATTEMPTS} setup attempts"));
        }
        let next = Reservation::new()?;
        ports = next.ports;
        reserved = Some(next);
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// Which port something else takes.
    type Which = fn(Ports) -> u16;

    /// Stands in for the daemon: binds the ports it is given, as the daemon
    /// does, and reports a failure in the daemon's own words.
    #[derive(Default)]
    struct StandIn {
        /// Attempts (from 1) at whose handoff something else takes this port.
        taken: Vec<(u32, Which)>,
        /// A failure with no collision.
        broken: Option<&'static str>,
        launches: Vec<Ports>,
        log: String,
        discarded: Vec<u32>,
        notes: Vec<String>,
        /// Whatever holds the ports: the daemon's and the intruder's.
        daemon: Vec<TcpListener>,
        intruder: Vec<TcpListener>,
        /// The sockets of the reservation handed over for the next launch.
        handed_over: Vec<(u16, TcpListener)>,
    }

    impl StandIn {
        /// The socket for `port`: the one handed over if there is one, so that
        /// no other process can take the port between the handoff and this
        /// bind (#253), or else a new bind.
        fn bind(&mut self, port: u16) -> std::io::Result<TcpListener> {
            match self.handed_over.iter().position(|&(p, _)| p == port) {
                Some(i) => Ok(self.handed_over.swap_remove(i).1),
                None => hold(port),
            }
        }
    }

    fn metrics(p: Ports) -> u16 {
        p.metrics
    }

    fn bgp(p: Ports) -> u16 {
        p.bgp
    }

    impl Launch for StandIn {
        fn hand_over(&mut self, reserved: Option<Reservation>) {
            let Some(reserved) = reserved else { return };
            let p = reserved.ports;
            let order = [p.bgp, p.grpc, p.metrics, p.health];
            self.handed_over = order.into_iter().zip(reserved.held).collect();
        }

        async fn launch(&mut self, ports: Ports) -> Result<(), String> {
            self.launches.push(ports);
            self.log.clear();
            let attempt = u32::try_from(self.launches.len()).unwrap();
            // Something else takes these ports at the handoff.
            let taken: Vec<u16> = self
                .taken
                .iter()
                .filter(|&&(n, _)| n == attempt)
                .map(|(_, port)| port(ports))
                .collect();
            for port in taken {
                let socket = self.bind(port).unwrap();
                self.intruder.push(socket);
            }
            if let Some(why) = self.broken {
                self.log = format!("ERROR pathvectord: startup failed detail={why}\n");
                return Err(why.to_string());
            }
            let mut ready = Ok(());
            for (port, needed) in [
                (ports.bgp, false),
                (ports.grpc, true),
                (ports.metrics, true),
                (ports.health, false),
            ] {
                match self.bind(port) {
                    Ok(l) => self.daemon.push(l),
                    Err(e) => {
                        writeln!(self.log, "ERROR cannot bind 0.0.0.0:{port}: {e}").unwrap();
                        if needed {
                            ready = Err("pathvectord not ready".to_string());
                        }
                    }
                }
            }
            self.handed_over.clear();
            ready
        }

        fn daemon_log(&self) -> String {
            self.log.clone()
        }

        async fn discard(&mut self, attempt: u32) -> Result<String, String> {
            self.daemon.clear();
            self.discarded.push(attempt);
            Ok(format!("attempt-{attempt}.log"))
        }

        fn note(&mut self, message: String) {
            self.notes.push(message);
        }
    }

    async fn run(stand_in: &mut StandIn, retry: bool) -> Result<(), String> {
        let reserved = Reservation::new().unwrap();
        let ports = reserved.ports;
        start(stand_in, Some(reserved), ports, retry).await
    }

    /// The failure seen: the ports were chosen, released, and one of them was
    /// then given to the harness's own mock RTR cache.
    #[test]
    fn a_reserved_port_is_given_to_nothing_else() {
        let reserved = Reservation::new().unwrap();
        let p = reserved.ports;
        for port in [p.bgp, p.grpc, p.metrics, p.health] {
            let e = hold(port).expect_err("held");
            assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
        }
    }

    /// Dropping a reservation releases its ports. Another process can take
    /// one of them between the release and the test's bind (seen in 7 of
    /// 2,000 runs with other processes binding free ports), so only that
    /// failure is tried again, on new ports; a reservation that kept its ports
    /// fails every try.
    #[test]
    fn a_dropped_reservation_releases_its_ports() {
        const TRIES: usize = 5;
        let mut taken = Vec::new();
        for _ in 0..TRIES {
            let reserved = Reservation::new().unwrap();
            let p = reserved.ports;
            drop(reserved);
            match Reservation::of(p) {
                Ok(_again) => {
                    assert!(hold(p.metrics).is_err());
                    return;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => taken.push(p),
                Err(e) => panic!("{e}"),
            }
        }
        panic!("not released in {TRIES} tries: {taken:?}");
    }

    #[tokio::test]
    async fn a_port_taken_at_the_handoff_is_retried_on_new_ports() {
        let mut s = StandIn {
            taken: vec![(1, metrics)],
            ..StandIn::default()
        };
        assert_eq!(run(&mut s, true).await, Ok(()));
        assert_eq!(s.launches.len(), 2);
        assert_ne!(s.launches[0].metrics, s.launches[1].metrics);
        assert_eq!(s.discarded, [1], "the failed daemon is stopped");
        assert_eq!(s.notes.len(), 1);
        let taken = s.launches[0].metrics.to_string();
        assert!(
            s.notes[0].contains("metrics_port") && s.notes[0].contains(&taken),
            "{}",
            s.notes[0]
        );
        assert!(s.notes[0].contains("attempt-1.log"), "{}", s.notes[0]);
    }

    /// The daemon comes up without a BGP listener; no session could follow.
    #[tokio::test]
    async fn a_collision_the_daemon_survives_is_still_retried_before_the_workload() {
        let mut s = StandIn {
            taken: vec![(1, bgp)],
            ..StandIn::default()
        };
        assert_eq!(run(&mut s, true).await, Ok(()));
        assert_eq!((s.launches.len(), s.discarded.len()), (2, 1));
    }

    #[tokio::test]
    async fn retries_are_bounded() {
        let mut s = StandIn {
            taken: (1..=ATTEMPTS + 1).map(|n| (n, metrics as Which)).collect(),
            ..StandIn::default()
        };
        let e = run(&mut s, true).await.unwrap_err();
        assert!(
            e.contains("metrics_port") && e.contains("3 setup attempts"),
            "{e}"
        );
        assert_eq!(s.launches.len(), ATTEMPTS as usize);
        assert_eq!(s.discarded, [1, 2, 3]);
    }

    #[tokio::test]
    async fn any_other_failure_stands_as_it_is() {
        let mut s = StandIn {
            broken: Some("invalid configuration"),
            ..StandIn::default()
        };
        assert_eq!(
            run(&mut s, true).await,
            Err("invalid configuration".to_string())
        );
        assert_eq!((s.launches.len(), s.discarded.len()), (1, 0));
        assert!(s.notes.is_empty());
    }

    #[tokio::test]
    async fn nothing_is_retried_once_the_workload_has_started() {
        for (port, ok) in [(metrics as Which, false), (bgp, true)] {
            let mut s = StandIn {
                taken: vec![(1, port)],
                ..StandIn::default()
            };
            let result = run(&mut s, false).await;
            assert_eq!(result.is_ok(), ok, "{result:?}");
            if let Err(e) = result {
                assert!(e.starts_with("pathvectord not ready; "), "{e}");
            }
            assert_eq!((s.launches.len(), s.discarded.len()), (1, 0));
            assert!(s.notes[0].contains("not retried"), "{}", s.notes[0]);
        }
    }

    const PORTS: Ports = Ports {
        bgp: 41735,
        grpc: 37059,
        metrics: 38363,
        health: 34535,
    };

    /// Each line is verbatim from `pathvectord`: collisions forced against it
    /// at `2c7709a` and `30aec5ae`, except the first, from the run that
    /// aborted by chance.
    #[test]
    fn the_daemons_own_reports_are_recognised() {
        for (line, key, port) in [
            (
                "2026-11-30T23:08:26.503526Z  WARN pathvectord::daemon::bootstrap: metrics \
                 endpoint unavailable — running without Prometheus export port=38363 \
                 error=failed to create HTTP listener: Address already in use (os error 98)",
                "metrics_port",
                38363,
            ),
            (
                "2026-11-30T23:32:57.555636Z ERROR pathvectord::daemon::peer: BGP listener failed \
                 to bind; operating in dial-only mode for this address family addr=0.0.0.0:41447 \
                 error=Address already in use (os error 98)",
                "bgp_port",
                41447,
            ),
            (
                "2026-11-30T23:26:42.448614Z ERROR pathvectord::supervision: task lost — running \
                 degraded task=\"metrics_exporter\" detail=\"metrics endpoint on port 41713 \
                 unavailable: failed to create HTTP listener: Address already in use (os error \
                 98)\" reason=\"metrics_exporter_down\"",
                "metrics_port",
                41713,
            ),
            (
                "2026-11-30T23:27:57.577421Z ERROR pathvectord::daemon::bootstrap: BGP listener \
                 failed; dial-only for this address family detail=\"cannot bind 0.0.0.0:42569: \
                 Address already in use (os error 98)\"",
                "bgp_port",
                42569,
            ),
            (
                "2026-11-30T23:29:12.545881Z ERROR pathvectord::grpc: gRPC management API cannot \
                 listen addr=127.0.0.1:39571 error=Address already in use (os error 98)",
                "grpc_port",
                39571,
            ),
            (
                "2026-11-30T23:30:27.556692Z ERROR pathvectord::supervision: startup failed \
                 reason=\"health_listener_bind_failed\" detail=\"cannot bind 127.0.0.1:34365: \
                 Address already in use (os error 98)\"",
                "health_port",
                34365,
            ),
        ] {
            let mut ports = Ports {
                bgp: 1001,
                grpc: 1002,
                metrics: 1003,
                health: 1004,
            };
            match key {
                "bgp_port" => ports.bgp = port,
                "grpc_port" => ports.grpc = port,
                "metrics_port" => ports.metrics = port,
                _ => ports.health = port,
            }
            assert_eq!(
                collision(line, ports),
                Some(Collision { key, port }),
                "{line}"
            );
        }
    }

    #[test]
    fn other_errors_are_not_collisions() {
        for line in [
            "ERROR cannot bind 0.0.0.0:41735: Permission denied (os error 13)",
            // All that `2c7709a` says when its gRPC port is taken.
            "ERROR pathvectord::grpc: gRPC server terminated with error error=transport error",
            // Another port, and one that only starts like ours.
            "ERROR cannot bind 0.0.0.0:179: Address already in use (os error 98)",
            "ERROR cannot bind 0.0.0.0:417350: Address already in use (os error 98)",
            "INFO BGP listener started addr=0.0.0.0:41735",
        ] {
            assert_eq!(collision(line, PORTS), None, "{line}");
        }
    }
}
