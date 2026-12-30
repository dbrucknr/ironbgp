//! The receiving router: everything the soak asks of it. FRR, by its own
//! dump of its table; or Juniper vJunos-router, by the route judge's reader
//! (`crate::judge::junos`). Another router needs, here: its table with
//! attributes, at the run's route count and in minutes; its record of the
//! session; the next hop it gives a blocked probe address; and a topology and
//! configuration in `lab/soak`.

use std::io::BufReader;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use super::model::{Comparison, HELD, List, net};
use super::mrt;
use super::records::{Checkpoint, RouterRead, Set};
use crate::exec::{docker_exec, now};
use crate::frr::Frr;
use crate::judge::junos::{self, Cli, Neighbor};
use crate::judge::model::{Family, Net, SPEAKER_V4};
use crate::judge::router::{Kind, Router as Judge};
use crate::router::Receiver;

pub(super) const COMMAND: Duration = Duration::from_secs(30);
/// The table's dump: how long bgpd may take to write it.
const DUMP: Duration = Duration::from_secs(300);

/// Waits, in the router's container, until no process there holds `$1` open,
/// seen on two reads a second apart, for at most `$2` seconds.
///
/// The dump command returning says nothing about the file. bgpd opens it
/// within the command, but writes it later from an event of its own, and
/// closes it only once both families are in (`bgp_dump_set` and
/// `bgp_dump_interval_func` in FRR's `bgpd/bgp_dump.c`). Read before then, it
/// ends early on a whole record and looks like a table missing routes: at a
/// million routes, most of them (2026-12-21). The event opens the file again
/// before writing, so one read that finds it closed could fall in between.
const UNTIL_CLOSED: &str = r#"f=$1; end=$(( $(date +%s) + $2 )); closed=0
while [ "$closed" -lt 2 ]; do
  if ls -l /proc/[0-9]*/fd 2>/dev/null | awk -v f="$f" '$NF == f { h = 1 } END { exit !h }'; then
    closed=0
  else
    closed=$((closed + 1))
  fi
  if [ "$closed" -lt 2 ]; then
    if [ "$(date +%s)" -ge "$end" ]; then echo "still being written after $2 s: $f" >&2; exit 1; fi
    sleep 1
  fi
done"#;

/// The most routes of the full table with vJunos. The runner holds Junos's
/// two replies and their parsed form in memory at once, some 50 KB a route by
/// estimate: about 5 GB at 100,000 routes. Past this the run is refused, not
/// judged by less.
pub const JUNOS_ROUTES: usize = 150_000;
/// vJunos: seconds the session must have been up before the run, as in the
/// route judge (`judge::run`).
const JUNOS_STABLE: u64 = 20;
/// vJunos: the sink's address on its link to the router
/// (`lab/soak/topology.vjunos.clab.yml`).
const JUNOS_SINK: &str = "192.0.2.66";

/// The topology file in `lab/soak`.
#[must_use]
pub fn topology(kind: Kind) -> &'static str {
    match kind {
        Kind::Vjunos => "topology.vjunos.clab.yml",
        _ => "topology.clab.yml",
    }
}

/// The node that has the speaker's network namespace and its address.
#[must_use]
pub fn speaker_node(kind: Kind) -> &'static str {
    match kind {
        Kind::Vjunos => "netns",
        _ => "speaker",
    }
}

/// Seconds from the deployment to the session, the router's start included.
#[must_use]
pub fn starts_within(kind: Kind) -> f64 {
    match kind {
        Kind::Vjunos => 900.0,
        _ => 120.0,
    }
}

/// The most octets a route takes in the files [`Router::compare`] writes.
/// Junos indents its JSON.
#[must_use]
pub fn table_route(kind: Kind) -> f64 {
    match kind {
        Kind::Vjunos => 10_000.0,
        _ => 110.0,
    }
}

/// What Junos says of the session. Its count of sessions is how often one
/// went down, and one more while one is up. A session said to be up without
/// its connection's ports could not be told from the next one: an error.
fn junos_session(t: f64, said: Result<Option<Neighbor>, String>) -> RouterRead {
    let mut read = RouterRead {
        t,
        error: None,
        state: String::new(),
        established_count: 0,
        local_port: 0,
        remote_port: 0,
        uptime_secs: 0,
    };
    match said {
        Err(e) => read.error = Some(e),
        Ok(None) => read.state = "no such neighbour".into(),
        Ok(Some(n)) => {
            let up = n.state == "Established";
            if up && n.ports.is_none() {
                read.error = Some("Established, with no ports".into());
            }
            read.established_count = n.flaps as u64 + u64::from(up);
            (read.local_port, read.remote_port) = n.ports.unwrap_or_default();
            read.uptime_secs = n.since;
            read.state = n.state;
        }
    }
    read
}

/// Compares Junos's table with the list, from the replies to
/// `junos::table_command` and `junos::received_command`. `junos::tables`
/// gives the next hop as received, and says so in the route when Junos does
/// not discard by it or changed anything else. What it lists apart is no
/// better than a wrong route here: the soak's policy accepts every route.
fn junos_compare(list: &List, table: &str, received: &str) -> Result<Checkpoint, String> {
    let (rib, refused) = junos::tables(Family::Ipv4, table, received)?;
    let mut c = Comparison::as_received(list);
    for (net, mut route) in rib.routes {
        if rib.stale.contains(&net) {
            route.other.push("stale".into());
        }
        c.route(net, &route);
    }
    for (net, mut route) in refused {
        route.other.push("refused by the import policy".into());
        c.route(net, &route);
    }
    for what in &rib.unselected {
        c.unused(what);
    }
    Ok(c.finish())
}

pub struct Router {
    pub container: String,
    /// The route judge's view of the same router; with `junos`, vJunos.
    judge: Judge,
}

impl Router {
    /// FRR, or, given its CLI, vJunos.
    #[must_use]
    pub fn new(container: String, junos: Option<Cli>) -> Self {
        Router {
            judge: Judge {
                kind: if junos.is_some() {
                    Kind::Vjunos
                } else {
                    Kind::Frr
                },
                container: container.clone(),
                bmp: None,
                junos,
                short_read: None,
            },
            container,
        }
    }

    /// # Errors
    ///
    /// When the soak cannot use this kind of router yet.
    pub fn supported(kind: Kind) -> Result<(), String> {
        if matches!(kind, Kind::Frr | Kind::Vjunos) {
            return Ok(());
        }
        Err(format!(
            "the soak has no way yet to read {kind:?}'s full table (tools/ironbgp-lab/src/soak/router.rs says what it needs): use --router frr or vjunos"
        ))
    }

    /// Whether an answer takes seconds: each is an SSH connection, at most
    /// two a second.
    #[must_use]
    pub fn answers_slowly(&self) -> bool {
        self.judge.junos.is_some()
    }

    /// Whether the run may begin: the session is up. vJunos: it has been for
    /// `JUNOS_STABLE` seconds, with the link's addresses in use.
    ///
    /// # Errors
    ///
    /// Why it may not yet.
    pub async fn ready(&self) -> Result<(), String> {
        if self.judge.junos.is_some() {
            return match self.judge.stable_for(JUNOS_STABLE).await? {
                Some(_) => Ok(()),
                None => Err(format!("not Established for {JUNOS_STABLE} s")),
            };
        }
        let read = self.session().await;
        if read.state == "Established" {
            Ok(())
        } else {
            Err(read.error.unwrap_or(read.state))
        }
    }

    async fn vtysh(&self, commands: &[&str], timeout: Duration) -> Result<String, String> {
        let mut args = vec!["vtysh"];
        for c in commands {
            args.extend(["-c", c]);
        }
        Ok(docker_exec(&self.container, &args, timeout).await?.stdout)
    }

    /// What the router says it is.
    ///
    /// # Errors
    ///
    /// When it cannot be asked or does not say.
    pub async fn version(&self) -> Result<String, String> {
        if self.judge.junos.is_some() {
            return self.judge.version().await;
        }
        let frr = Frr {
            container: self.container.clone(),
        };
        Ok(frr.version().await?.value)
    }

    /// Which session the router has, now.
    pub async fn session(&self) -> RouterRead {
        if self.judge.junos.is_some() {
            let said = tokio::time::timeout(COMMAND, self.judge.junos_neighbor())
                .await
                .unwrap_or_else(|_| Err(format!("no answer within {COMMAND:?}")));
            return junos_session(now(), said);
        }
        let frr = Frr {
            container: self.container.clone(),
        };
        let r = frr.session_identity(super::judge::speaker()).await;
        let mut read = RouterRead {
            t: now(),
            error: None,
            state: String::new(),
            established_count: 0,
            local_port: 0,
            remote_port: 0,
            uptime_secs: 0,
        };
        match r {
            Err(e) => read.error = Some(e),
            Ok(o) => {
                read.t = o.at;
                read.state = o.value.state;
                read.established_count = o.value.established_count;
                read.local_port = o.value.local_port;
                read.remote_port = o.value.remote_port;
                read.uptime_secs = o.value.uptime_secs;
            }
        }
        read
    }

    /// The files [`Router::compare`] writes to `tables/` for the checkpoint
    /// `label`: at least one, the table itself first.
    #[must_use]
    pub fn files(&self, label: &str) -> Vec<String> {
        let name = label.replace(' ', "-");
        if self.judge.junos.is_some() {
            vec![format!("{name}.json"), format!("{name}-received.json")]
        } else {
            vec![format!("{name}.mrt")]
        }
    }

    /// The router's table, compared with the list and left in `files` in
    /// `tables/` of the run directory. FRR: written by bgpd itself. vJunos:
    /// Junos's own JSON, and the routes as it received them.
    ///
    /// # Errors
    ///
    /// When it cannot be written or read whole.
    pub async fn compare(
        &self,
        dir: &Path,
        files: &[String],
        list: List,
    ) -> Result<Checkpoint, String> {
        if let Some(cli) = &self.judge.junos {
            let table = cli.json(&junos::table_command(Family::Ipv4)).await?;
            let received = cli.json(&junos::received_command(Family::Ipv4)).await?;
            let paths: Vec<_> = files.iter().map(|f| dir.join("tables").join(f)).collect();
            return tokio::task::spawn_blocking(move || {
                for (path, text) in paths.iter().zip([&table, &received]) {
                    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?;
                }
                junos_compare(&list, &table, &received)
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        let name = files.first().ok_or("no file to write the table to")?;
        let there = format!("/tables/{name}");
        self.vtysh(
            &[
                "configure terminal",
                &format!("dump bgp routes-mrt {there}"),
            ],
            DUMP,
        )
        .await?;
        let within = DUMP.as_secs().to_string();
        docker_exec(
            &self.container,
            &["sh", "-c", UNTIL_CLOSED, "sh", &there, &within],
            DUMP + COMMAND,
        )
        .await?;
        docker_exec(&self.container, &["chmod", "644", &there], COMMAND).await?;
        let path = dir.join("tables").join(name);
        tokio::task::spawn_blocking(move || {
            let file =
                std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut c = Comparison::new(&list);
            mrt::read(
                BufReader::with_capacity(1 << 20, file),
                SPEAKER_V4,
                |net, route| c.route(net, route),
            )?;
            Ok(c.finish())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Whether the router's kernel discards packets to `addr`: a block of a
    /// probe address that has taken effect. vJunos: the forwarding table of
    /// its kernel, from which the forwarding plane is programmed; the probes
    /// judge that one.
    ///
    /// # Errors
    ///
    /// When it cannot be asked.
    pub async fn discards(&self, addr: Ipv4Addr) -> Result<bool, String> {
        let net = format!("{addr}/32");
        if let Some(cli) = &self.judge.junos {
            let net = Net::parse(&net)?;
            return junos::discards(&cli.json(&junos::discards_command(&net)).await?, &net);
        }
        let args = ["ip", "-4", "route", "show", "type", "blackhole", &net];
        let out = docker_exec(&self.container, &args, COMMAND).await?.stdout;
        Ok(!out.trim().is_empty())
    }

    /// The router's view, for the evidence. Not its table: at millions of
    /// routes its JSON is gigabytes, and the checkpoints have it.
    /// Each reply is given to `save` as it comes, so that a slow one after it
    /// cannot cost it.
    pub async fn diagnostics(&self, mut save: impl FnMut(&str, &str)) {
        if let Some(cli) = &self.judge.junos {
            for (file, cmd) in [
                ("router-summary.txt", "show bgp summary | no-more"),
                (
                    "router-neighbor.txt",
                    "show bgp neighbor 198.51.100.2 | no-more",
                ),
                ("router-memory.txt", "show task memory | no-more"),
                ("router-log.txt", "show log messages | last 200 | no-more"),
                ("router-config.txt", "show configuration | no-more"),
            ] {
                let said = tokio::time::timeout(COMMAND, cli.raw(cmd)).await;
                let said = said.unwrap_or_else(|_| Err(format!("no answer within {COMMAND:?}")));
                save(file, &said.unwrap_or_else(|e| e));
            }
            return;
        }
        for (file, cmd) in [
            ("router-summary.json", "show bgp summary json"),
            ("router-neighbor.json", "show bgp neighbors json"),
            ("router-memory.txt", "show memory bgpd"),
            ("router-config.txt", "show running-config"),
        ] {
            let said = self.vtysh(&[cmd], COMMAND).await;
            save(file, &said.unwrap_or_else(|e| e));
        }
    }

    /// Fault: one route refused from now on.
    ///
    /// # Errors
    ///
    /// When the router refuses the change.
    pub async fn refuse_one(&self) -> Result<(), String> {
        if let Some(cli) = &self.judge.junos {
            let term = "policy-options policy-statement SOAK-IN term refused";
            return cli
                .configure(&format!(
                    "set {term} from route-filter {} exact; set {term} then reject; insert {term} before term block",
                    net(Set::Bulk, 3)
                ))
                .await;
        }
        self.vtysh(
            &[
                "configure terminal",
                &format!("ip prefix-list REFUSED seq 5 permit {}", net(Set::Bulk, 3)),
                "route-map SOAK-IN deny 5",
                "match ip address prefix-list REFUSED",
            ],
            COMMAND,
        )
        .await
        .map(|_| ())
    }

    /// Fault: forwards to the held probe address for a second (vJunos: and
    /// for as long as the commit that ends it takes).
    ///
    /// # Errors
    ///
    /// When the rule cannot be added or removed.
    pub async fn leak(&self) -> Result<(), String> {
        if let Some(cli) = &self.judge.junos {
            // A static route is preferred to BGP's for the same prefix.
            let route = format!("routing-options static route {HELD}/32");
            cli.configure(&format!("set {route} next-hop {JUNOS_SINK}"))
                .await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            return cli.configure(&format!("delete {route}")).await;
        }
        // By a rule, beside the route: FRR puts its own back when it is gone.
        let script = format!(
            "ip route add {HELD}/32 dev eth3 table 100 && ip rule add to {HELD}/32 table 100 && sleep 1 && ip rule del to {HELD}/32 table 100"
        );
        docker_exec(&self.container, &["sh", "-c", &script], COMMAND)
            .await
            .map(|_| ())
    }

    /// Fault: resets the session.
    ///
    /// # Errors
    ///
    /// When the router refuses.
    pub async fn reset(&self) -> Result<(), String> {
        self.judge.clear().await
    }
}

// `UNTIL_CLOSED` runs in the router's Linux container and reads `/proc`, so
// these run it on a Linux host only.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use super::UNTIL_CLOSED;

    /// A process that holds `path` open for `secs`, as bgpd holds its dump. One
    /// process, so that killing it ends the hold: the shell becomes the `sleep`.
    fn holder(path: &std::path::Path, secs: u32) -> Child {
        let child = Command::new("sh")
            .args(["-c", "exec 3>>\"$1\"; exec sleep \"$2\"", "sh"])
            .arg(path)
            .arg(secs.to_string())
            .spawn()
            .unwrap();
        // Until it has the file open.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_dir(format!("/proc/{}/fd", child.id()))
            .unwrap()
            .any(|fd| std::fs::read_link(fd.unwrap().path()).is_ok_and(|l| l == path))
        {
            assert!(
                Instant::now() < deadline,
                "the holder never opened the file"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    /// A file of its own for each test, in a directory removed first.
    fn file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("soak-router-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("table.mrt")
    }

    fn wait(path: &std::path::Path, within: u32) -> (bool, Duration) {
        let start = Instant::now();
        let ok = Command::new("sh")
            .args(["-c", UNTIL_CLOSED, "sh"])
            .arg(path)
            .arg(within.to_string())
            .status()
            .unwrap()
            .success();
        (ok, start.elapsed())
    }

    /// The defect of 2026-12-21: the table was read while bgpd still wrote it.
    #[test]
    fn the_wait_ends_only_once_the_writer_has_closed_the_file() {
        let path = file("closed");
        let mut child = holder(&path, 4);
        let (ok, took) = wait(&path, 60);
        let _ = child.wait();
        assert!(ok);
        assert!(
            took >= Duration::from_secs(3),
            "returned while the file was open: {took:?}"
        );
    }

    /// Its control: a file nobody holds is waited for only the two reads.
    #[test]
    fn a_file_nobody_holds_is_not_waited_for() {
        let path = file("nobody");
        std::fs::write(&path, b"").unwrap();
        let (ok, took) = wait(&path, 60);
        assert!(ok);
        assert!(took < Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn a_file_held_past_the_limit_is_an_error() {
        let path = file("limit");
        let mut child = holder(&path, 10);
        let (ok, took) = wait(&path, 2);
        let _ = child.kill();
        let _ = child.wait();
        assert!(!ok);
        assert!(took < Duration::from_secs(6), "{took:?}");
    }
}

/// vJunos, from replies of Junos 26.2R1.
#[cfg(test)]
mod junos_tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::soak::records::Ask;

    const TABLE: &str = include_str!("../../tests/fixtures/vjunos-26.2R1/rib-ipv4.json");
    const RECEIVED: &str = include_str!("../../tests/fixtures/vjunos-26.2R1/received-ipv4.json");
    const NEIGHBOR: &str =
        include_str!("../../tests/fixtures/vjunos-26.2R1/neighbor-established.json");

    /// Three routes of the full table at version 2, and the held address.
    fn list() -> List {
        let mut l = List::new(3, 2);
        for (set, count, version) in [(Set::Bulk, 3, 2), (Set::Held, 1, 1)] {
            l.apply(&Ask {
                seq: 0,
                t: 0.0,
                set,
                announce: true,
                first: 0,
                step: 1,
                count,
                version,
            });
        }
        l
    }

    /// What that list is at the router: each address, and the community that
    /// names its version.
    const HELD_ROUTES: [(&str, &str); 4] = [
        ("100.64.0.0", "64496:1002"),
        ("100.64.0.1", "64496:1002"),
        ("100.64.0.2", "64496:1002"),
        ("203.0.113.20", "64496:1001"),
    ];

    fn table_of(reply: &mut Value) -> &mut Value {
        reply
            .pointer_mut("/route-information/0/route-table/0")
            .unwrap()
    }

    fn entry<'a>(reply: &'a mut Value, addr: &str) -> &'a mut Value {
        table_of(reply)["rt"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| r["rt-destination"][0]["data"] == addr)
            .unwrap()
            .pointer_mut("/rt-entry/0")
            .unwrap()
    }

    /// Has the header count what the reply holds, as Junos's does.
    fn count(reply: &mut Value, total: usize, hidden: usize, inactive: usize) {
        for (k, n) in [
            ("destination-count", total),
            ("total-route-count", total),
            ("active-route-count", total - hidden - inactive),
            ("hidden-route-count", hidden),
        ] {
            table_of(reply)[k][0]["data"] = n.to_string().into();
        }
    }

    /// Junos's two replies with the recorded BGP routes replaced by
    /// `routes`, each made from the recorded 198.18.0.0/32.
    fn replies(routes: &[(&str, &str)]) -> (Value, Value) {
        let make = |text: &str| {
            let mut reply: Value = serde_json::from_str(text).unwrap();
            let rts = table_of(&mut reply)["rt"].as_array_mut().unwrap();
            let like = rts
                .iter()
                .find(|r| r["rt-destination"][0]["data"] == "198.18.0.0")
                .unwrap()
                .clone();
            rts.retain(|r| r["rt-entry"][0]["protocol-name"][0]["data"] != "BGP");
            for (addr, version) in routes {
                let mut r = like.clone();
                r["rt-destination"][0]["data"] = (*addr).into();
                let e = &mut r["rt-entry"][0];
                e["communities"] =
                    json!([{"community": [{"data": "64496:666"}, {"data": version}]}]);
                e["bgp-path-attributes"][0]["attr-as-path-effective"][0]["attr-value"][0]["data"] =
                    "64496 ?".into();
                // The controller asks for no MED.
                for med in ["metric", "med"] {
                    e.as_object_mut().unwrap().remove(med);
                }
                rts.push(r);
            }
            reply
        };
        let (mut table, mut received) = (make(TABLE), make(RECEIVED));
        // Seven routes of the lab's own beside them.
        let total = 7 + routes.len();
        count(&mut table, total, 0, 0);
        count(&mut received, total, 0, 0);
        (table, received)
    }

    fn compare(table: &Value, received: &Value) -> Checkpoint {
        junos_compare(&list(), &table.to_string(), &received.to_string()).unwrap()
    }

    fn counts(c: &Checkpoint) -> (usize, usize, usize) {
        (c.missing, c.extra, c.wrong_attributes)
    }

    #[test]
    fn junoss_table_equals_the_list() {
        let (t, r) = replies(&HELD_ROUTES);
        let c = compare(&t, &r);
        assert_eq!((c.expected, c.held), (4, 4));
        assert_eq!(counts(&c), (0, 0, 0), "{c:?}");
        // And with nothing asked for, nothing held.
        let (t, r) = replies(&[]);
        let none = List::new(3, 2);
        let c = junos_compare(&none, &t.to_string(), &r.to_string()).unwrap();
        assert_eq!((c.expected, c.held, counts(&c)), (0, 0, (0, 0, 0)));
    }

    #[test]
    fn a_route_missing_extra_or_old_shows() {
        let (t, r) = replies(&HELD_ROUTES[1..]);
        let c = compare(&t, &r);
        assert_eq!(counts(&c), (1, 0, 0));
        assert_eq!(c.examples, ["100.64.0.0/32: not held"]);

        let mut more = HELD_ROUTES.to_vec();
        more.push(("198.18.0.1", "64496:1001"));
        let (t, r) = replies(&more);
        assert_eq!(counts(&compare(&t, &r)), (0, 1, 0));

        let mut old = HELD_ROUTES;
        old[1].1 = "64496:1001";
        let (t, r) = replies(&old);
        assert_eq!(counts(&compare(&t, &r)), (0, 0, 1));
    }

    /// Received as asked, and not used as asked: each shows, for a route of
    /// the full table and for a probe address.
    #[test]
    fn a_route_junos_does_not_discard_by_shows() {
        for addr in ["100.64.0.1", "203.0.113.20"] {
            let (mut t, r) = replies(&HELD_ROUTES);
            entry(&mut t, addr)["nhh"][0]["nh-type"][0]["data"] = "Router".into();
            let c = compare(&t, &r);
            assert_eq!(counts(&c), (0, 0, 1), "{addr}");
            assert!(c.examples[0].contains("not Discard"), "{c:?}");

            let (mut t, r) = replies(&HELD_ROUTES);
            let e = entry(&mut t, addr);
            e["active-tag"] = json!([{}]);
            e["hidden-reason"] = json!([{"data": "Rejected by import policy"}]);
            count(&mut t, 11, 1, 0);
            let c = compare(&t, &r);
            assert_eq!(counts(&c), (0, 0, 1), "{addr}");
            assert!(c.examples[0].contains("refused by the import policy"));

            let (mut t, r) = replies(&HELD_ROUTES);
            entry(&mut t, addr)["active-tag"] = json!([{}]);
            count(&mut t, 11, 0, 1);
            let c = compare(&t, &r);
            assert_eq!(counts(&c), (1, 1, 0), "{addr}");
            assert!(c.examples[0].contains("not used"), "{c:?}");

            let (mut t, r) = replies(&HELD_ROUTES);
            entry(&mut t, addr)["bgp-rt-flag"] = json!([{"data": "Stale Accepted"}]);
            assert_eq!(counts(&compare(&t, &r)), (0, 0, 1), "{addr}");

            let (t, mut r) = replies(&HELD_ROUTES);
            entry(&mut r, addr)["nh"][0]["to"][0]["data"] = "198.51.100.9".into();
            assert_eq!(counts(&compare(&t, &r)), (0, 0, 1), "{addr}");
        }
    }

    /// A read that is not whole is an error, never a shorter table.
    #[test]
    fn a_read_that_is_not_whole_is_an_error() {
        let (t, r) = replies(&HELD_ROUTES);
        let (t, r) = (t.to_string(), r.to_string());
        let compare = |t: &str, r: &str| junos_compare(&list(), t, r);
        compare(&t, &r).unwrap();
        assert!(compare(&t[..t.len() - 1], &r).is_err());
        assert!(compare(&t, &r[..r.len() - 1]).is_err());
        assert!(compare("error: timeout communicating with routing daemon", &r).is_err());
        assert!(compare(&junos::shorten(&t, 2).unwrap(), &r).is_err());
        let (_, fewer) = replies(&HELD_ROUTES[1..]);
        assert!(compare(&t, &fewer.to_string()).is_err());
    }

    #[test]
    fn the_session_is_what_junos_reports() {
        let up = junos::parse_neighbor(NEIGHBOR).unwrap().unwrap();
        let r = junos_session(5.0, Ok(Some(up.clone())));
        assert_eq!(
            r,
            RouterRead {
                t: 5.0,
                error: None,
                state: "Established".into(),
                established_count: 1,
                local_port: 179,
                remote_port: 35106,
                uptime_secs: 1,
            }
        );
        // Down once and up again: the second session. Down: no session more.
        let again = Neighbor {
            flaps: 1,
            ..up.clone()
        };
        assert_eq!(junos_session(5.0, Ok(Some(again))).established_count, 2);
        let down = Neighbor {
            state: "Active".into(),
            flaps: 1,
            ports: None,
            ..up.clone()
        };
        let r = junos_session(5.0, Ok(Some(down)));
        assert_eq!((r.established_count, r.error), (1, None));
        // What cannot be read is an error, not a session.
        let portless = Neighbor { ports: None, ..up };
        assert!(junos_session(5.0, Ok(Some(portless))).error.is_some());
        assert!(junos_session(5.0, Err("x".into())).error.is_some());
        assert_ne!(junos_session(5.0, Ok(None)).state, "Established");
    }

    /// The lab's files agree with what this module expects of them.
    #[test]
    fn the_labs_files_agree_with_the_reader() {
        let conf = include_str!("../../../../lab/soak/router/vjunos.conf");
        assert!(conf.contains("community BLOCK members 64496:666;"));
        assert!(conf.contains("next-hop discard;"));
        // `refuse_one` inserts its term before this one.
        assert!(conf.contains("policy-statement SOAK-IN {\n        term block {"));
        assert!(conf.contains(&format!("route 203.0.113.0/24 next-hop {JUNOS_SINK};")));
        let topology = include_str!("../../../../lab/soak/topology.vjunos.clab.yml");
        assert!(topology.contains(&format!("ip addr add {JUNOS_SINK}/30 dev eth1")));
    }
}
