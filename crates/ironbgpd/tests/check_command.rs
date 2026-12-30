//! Issue #234: `ironbgpd check <config>` and the start it previews, driven
//! as real processes.
//!
//! The rules themselves are tested next to their code
//! (`src/validation/tests.rs`, `src/preflight.rs`). What only a real process
//! shows is the exit status, what reaches stderr and stdout, that a refused
//! start leaves every port unbound and every file as it was, and that `check`
//! and a start agree.

use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "common/ports.rs"]
mod ports;

use ports::free_ports;

struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ironbgpd.toml"), config).unwrap();
        Self { dir }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("ironbgpd.toml")
    }

    fn with_sidecar(self, text: &str) -> Self {
        fs::write(self.dir.path().join("dynamic_peers.toml"), text).unwrap();
        self
    }

    /// Every file in the directory with its contents, to see what a run changed.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    fn check(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .arg("check")
            .arg(self.config())
            .output()
            .unwrap()
    }

    /// Starts the daemon on the config and returns how it ended: its exit
    /// code and stderr, or `None` if it was still running after `wait`.
    fn start(&self, wait: Duration) -> Option<Output> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .arg(self.config())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + wait;
        loop {
            if child.try_wait().unwrap().is_some() {
                return Some(child.wait_with_output().unwrap());
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Free, distinct ports for the three listeners, so a start of a *valid*
/// config is not mistaken for a refusal because the default ports are taken,
/// and no config is refused for giving two listeners one port.
fn ports() -> String {
    let [grpc, bgp, health] = free_ports();
    format!("grpc_port = {grpc}\nbgp_port = {bgp}\nhealth_port = {health}\n")
}

/// With the limits whose absence is itself a warning (ADR-093).
const BASE: &str = "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
                    max_originated_routes_v4 = 1000\nmax_originated_routes_v6 = 1000\n";

fn peer(address: &str, remote_as: u32, extra: &str) -> String {
    format!("\n[[peers]]\naddress = \"{address}\"\nremote_as = {remote_as}\n{extra}")
}

/// A configuration with several unrelated faults, each from a different rule.
fn broken() -> String {
    format!(
        "{BASE}hold_time = 2\nconfederation_id = 23456\n{}{}{}{}",
        ports(),
        peer("192.0.2.1", 65001, "role = \"customer\"\n"),
        peer("192.0.2.2", 23456, ""),
        peer("192.0.2.2", 65002, "port = 0\n"),
    )
}

#[test]
fn check_accepts_a_good_configuration_and_changes_nothing() {
    let site = Site::new(&format!(
        "{BASE}{}{}",
        ports(),
        peer("192.0.2.1", 65002, "")
    ));
    let before = site.files();
    let output = site.check();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("ok (1 peer, 0 warnings)"),
        "{}",
        stdout(&output)
    );
    assert_eq!(before, site.files(), "check created or changed a file");
}

#[test]
fn check_reports_every_error_at_once_and_exits_1() {
    let site = Site::new(&broken());
    let before = site.files();
    let output = site.check();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    // One rule each: RFC 4271 §4.2 (hold time), RFC 6793 §3 (the confederation
    // identifier and the peer's AS), RFC 9234 §4 (role on an iBGP peer), the
    // peer port, the repeated address, and RFC 5065 §4 (the fixture's peer AS
    // 23456 is also its confederation_id): 7 in all.
    for expected in [
        "[daemon] hold_time",
        "[daemon] confederation_id",
        "[[peers]] 192.0.2.1 role",
        "[[peers]] 192.0.2.2 remote_as",
        "[[peers]] 192.0.2.2 port",
        "defined more than once",
    ] {
        assert!(err.contains(expected), "{expected:?} missing from:\n{err}");
    }
    assert!(err.contains("7 errors"), "{err}");
    assert_eq!(before, site.files());
}

/// A zero BGP Identifier (RFC 6286 §2.1) is well-formed TOML that breaks a
/// rule, so `check` lists it with the file's other errors instead of stopping
/// at it as if the file could not be read.
#[test]
fn check_reports_a_zero_bgp_identifier_with_the_other_errors() {
    let site = Site::new(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"0.0.0.0\"\nhold_time = 1\n\
         fib_required = true\nfib_install = false\n{}",
        ports()
    ));
    let output = site.check();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(!err.contains("failed to parse"), "{err}");
    for expected in [
        "[daemon] bgp_id",
        "[daemon] hold_time",
        "[daemon] fib_required",
    ] {
        assert!(err.contains(expected), "{expected:?} missing from:\n{err}");
    }
    assert!(err.contains("3 errors"), "{err}");
}

#[test]
fn a_start_refuses_what_check_refuses_and_binds_and_writes_nothing() {
    let site = Site::new(&broken());
    let before = site.files();
    let checked = stderr(&site.check());
    let started = site
        .start(Duration::from_secs(30))
        .expect("a refused start must exit, not run");
    assert_eq!(started.status.code(), Some(1));
    assert_eq!(stderr(&started), checked, "check and start disagree");
    assert_eq!(before, site.files(), "a refused start wrote a file");
}

/// The test holds the listener ports while the refused start runs: had it
/// tried to bind any, it would have said that the address was in use.
///
/// Checking afterwards that the ports can be bound proved little, since an
/// exited process holds no socket, and failed whenever another process took
/// one of them in between.
#[test]
fn a_refused_start_binds_no_port() {
    // Held on the wildcard, which a bind on loopback or on the wildcard
    // conflicts with (on Linux; BSD lets a specific address share a port with
    // it). Bound here and kept, so no other process can have them.
    let held: Vec<TcpListener> = (0..3)
        .map(|_| TcpListener::bind("0.0.0.0:0").unwrap())
        .collect();
    let port = |i: usize| held[i].local_addr().unwrap().port();
    let (grpc, bgp, health) = (port(0), port(1), port(2));
    let site = Site::new(&format!(
        "{BASE}grpc_port = {grpc}\nbgp_port = {bgp}\nhealth_port = {health}\nhold_time = 1\n"
    ));
    let started = site.start(Duration::from_secs(30)).expect("exits");
    assert_eq!(started.status.code(), Some(1));
    // The daemon logs to stdout.
    let said = format!("{}{}", stdout(&started), stderr(&started));
    assert!(
        !said.contains("Address already in use"),
        "a refused start tried to bind a port:\n{said}"
    );
}

#[test]
fn a_saved_peer_that_breaks_a_rule_is_refused_by_both() {
    let site = Site::new(&format!("{BASE}{}", ports()))
        .with_sidecar("version = 1\n[[peers]]\naddress = \"192.0.2.9\"\nremote_as = 23456\n");
    let output = site.check();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("192.0.2.9 remote_as"), "{err}");
    assert!(err.contains("from the sidecar"), "{err}");
    let started = site.start(Duration::from_secs(30)).expect("exits");
    assert_eq!(started.status.code(), Some(1));
}

/// Issue #338: TTL settings that cannot be applied stop `check` and a start
/// with a message naming the key; the same peer with a valid setting starts.
/// RFC 5082 §3 has GTSM send at 255, so `ebgp_multihop` beside it is refused,
/// and 0 hops of GTSM can never be met.
#[test]
fn ttl_settings_that_cannot_apply_are_refused_by_both() {
    for (extra, expected) in [
        (
            "ebgp_multihop = 2\nttl_security_hops = 1\n",
            "192.0.2.1 ttl_security_hops: cannot be combined with ebgp_multihop",
        ),
        (
            "ttl_security_hops = 0\n",
            "192.0.2.1 ttl_security_hops: 0 is out of range",
        ),
        (
            "ebgp_multihop = 256\n",
            "192.0.2.1 ebgp_multihop: 256 is out of range",
        ),
    ] {
        let site = Site::new(&format!(
            "{BASE}{}{}",
            ports(),
            peer("192.0.2.1", 64496, extra)
        ));
        let checked = site.check();
        assert_eq!(checked.status.code(), Some(1), "{extra}");
        assert!(
            stderr(&checked).contains(expected),
            "{extra}: {}",
            stderr(&checked)
        );
        let started = site.start(Duration::from_secs(30)).expect("exits");
        assert_eq!(started.status.code(), Some(1), "{extra}");
        assert_eq!(stderr(&started), stderr(&checked), "{extra}");
    }

    // Control: a valid multihop peer passes `check`.
    let site = Site::new(&format!(
        "{BASE}{}{}",
        ports(),
        peer("192.0.2.1", 64496, "ebgp_multihop = 2\n")
    ));
    let checked = site.check();
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
}

/// Issue #341: a peer's `shutdown_message` longer than RFC 9003 §3's 128
/// octets, or with a control character (§6), is refused by `check` and by a
/// start, as `[daemon] shutdown_message` is, rather than cut or sent as given.
/// The same peer with a message RFC 9003 allows is accepted.
#[test]
fn a_peers_shutdown_message_that_rfc_9003_rules_out_is_refused_by_both() {
    for (message, expected) in [
        (
            "x".repeat(129),
            "shutdown_message is 129 bytes; RFC 9003 §3 says to send no more than 128",
        ),
        (
            "a\\nb".to_owned(),
            "shutdown_message must not contain control characters (RFC 9003 §6)",
        ),
    ] {
        let site = Site::new(&format!(
            "{BASE}{}{}",
            ports(),
            peer(
                "192.0.2.1",
                65002,
                &format!("shutdown_message = \"{message}\"\n")
            )
        ));
        let checked = site.check();
        assert_eq!(checked.status.code(), Some(1), "{message}");
        assert!(stderr(&checked).contains(expected), "{}", stderr(&checked));
        let started = site
            .start(Duration::from_secs(30))
            .expect("a refused start must exit, not run");
        assert_eq!(started.status.code(), Some(1), "{message}");
        let said = format!("{}{}", stdout(&started), stderr(&started));
        assert!(said.contains(expected), "{said}");
    }

    let at_limit = Site::new(&format!(
        "{BASE}{}{}",
        ports(),
        peer(
            "192.0.2.1",
            65002,
            &format!("shutdown_message = \"{}\"\n", "é".repeat(64))
        )
    ));
    let output = at_limit.check();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // A saved peer is held to the same rule: one edited by hand is refused.
    let saved = Site::new(&format!("{BASE}{}", ports())).with_sidecar(&format!(
        "version = 1\n[[peers]]\naddress = \"192.0.2.9\"\nremote_as = 65009\n\
         shutdown_message = \"{}\"\n",
        "x".repeat(129)
    ));
    let output = saved.check();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("shutdown_message is 129 bytes"),
        "{}",
        stderr(&output)
    );
}

/// Issue #550, RFC 8481 §5: "Absent specific operator configuration, policy
/// MUST NOT be applied." A `[daemon.rpki]` table that does not say whether to
/// reject Invalid routes is refused by `check` and by a start, which say
/// what to set and why; either explicit value is accepted.
#[test]
fn a_cache_without_reject_invalid_is_refused_by_both() {
    let file = |setting: &str| {
        format!(
            "{BASE}{}\n[daemon.rpki]\nhost = \"127.0.0.1\"\nport = 1\n{setting}",
            ports()
        )
    };
    let expected = "[daemon.rpki] needs `reject_invalid`: set it to true";
    let site = Site::new(&file(""));
    let before = site.files();
    let checked = site.check();
    assert_eq!(checked.status.code(), Some(1), "{}", stderr(&checked));
    let err = stderr(&checked);
    assert!(err.contains(expected), "{err}");
    assert!(err.contains("RFC 8481 §5"), "{err}");
    let started = site
        .start(Duration::from_secs(30))
        .expect("a refused start must exit, not run");
    assert_eq!(started.status.code(), Some(1));
    assert_eq!(stderr(&started), err, "check and start disagree");
    assert_eq!(before, site.files(), "a file was written");

    for setting in ["reject_invalid = true", "reject_invalid = false"] {
        let output = Site::new(&file(setting)).check();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{setting}: {}",
            stderr(&output)
        );
    }
}

/// PERSISTENCE.md: where the file and the sidecar both name a peer, the file
/// wins. It is not an error, and `check` says so.
#[test]
fn a_peer_in_both_is_a_warning_not_an_error() {
    let site = Site::new(&format!(
        "{BASE}{}{}",
        ports(),
        peer("192.0.2.1", 65002, "")
    ))
    .with_sidecar("version = 1\n[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 64999\n");
    let output = site.check();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("has no effect"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("1 warning"), "{}", stdout(&output));
}

/// Issue #760: `check` says that a peer at an IPv6 link-local address cannot be
/// dialled, and accepts it, whether the file or the sidecar holds it: a daemon
/// must start on the peers it saved itself, and the operator must learn which
/// file to look in. fec0:: is outside fe80::/10 (RFC 4291 §2.4).
#[test]
fn check_warns_that_a_link_local_peer_cannot_be_dialled() {
    let in_file = |address| Site::new(&format!("{BASE}{}{}", ports(), peer(address, 65002, "")));
    let saved = Site::new(&format!("{BASE}{}", ports()))
        .with_sidecar("version = 1\n[[peers]]\naddress = \"fe80::2\"\nremote_as = 65002\n");
    for (site, warnings) in [(in_file("fe80::2"), 1), (saved, 1), (in_file("fec0::2"), 0)] {
        let from_sidecar = site.dir.path().join("dynamic_peers.toml").exists();
        let output = site.check();
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{err}");
        assert_eq!(err.matches("cannot be dialled").count(), warnings, "{err}");
        assert_eq!(err.contains("dynamic_peers.toml"), from_sidecar, "{err}");
        assert!(
            stdout(&output).contains(&format!("{warnings} warning")),
            "{}",
            stdout(&output)
        );
    }
}

/// #621: `check` warns that nothing limits originated routes, and still
/// accepts the configuration.
#[test]
fn check_warns_when_originated_routes_have_no_limit() {
    let site = Site::new(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n{}{}",
        ports(),
        peer("192.0.2.1", 65002, "")
    ));
    let output = site.check();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("max_originated_routes_v4/max_originated_routes_v6: is not set"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("1 warning"), "{}", stdout(&output));
}

/// Issue #438: a key that its table does not define is refused by `check` and
/// by a start, with the key, its table and its line, in every kind of table.
/// Before, only the two management tables refused one: `max_prefix = 10`
/// under `[[peers]]` was read as no prefix limit and `check` said `ok`.
#[test]
fn a_misspelt_key_in_any_table_is_refused_by_both() {
    let management_tls = "[daemon.management.tls]\ncertificate = \"c.pem\"\n\
                          private_key = \"k.pem\"\nclient_ca = \"ca.pem\"\n";
    // (where the key goes, the misspelt key, the table the error names)
    let cases = [
        ("[daemon]\n", "hold_tme = 30", "[daemon]"),
        (
            "[daemon.management]\n",
            "adress = \"127.0.0.1\"",
            "[daemon.management]",
        ),
        (
            management_tls,
            "read_client = []",
            "[daemon.management.tls]",
        ),
        (
            "[daemon.rpki]\nhost = \"127.0.0.1\"\nreject_invalid = false\n",
            "rejectinvalid = false",
            "[daemon.rpki]",
        ),
        (
            "[[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65002\n",
            "max_prefix = 10",
            "[[peers]]",
        ),
    ];
    for (table, line, name) in cases {
        let head = format!("{BASE}{}", ports());
        // `[daemon]` keys go in the `[daemon]` table that `BASE` opens.
        let text = if table == "[daemon]\n" {
            format!("{head}{line}\n")
        } else {
            format!("{head}\n{table}{line}\n")
        };
        let line_no = text.lines().position(|l| l == line).unwrap() + 1;
        let key = line.split(' ').next().unwrap();
        let site = Site::new(&text);
        let before = site.files();

        let checked = site.check();
        assert_eq!(
            checked.status.code(),
            Some(1),
            "{name}: {}",
            stderr(&checked)
        );
        let err = stderr(&checked);
        assert!(
            err.contains(&format!("unknown field `{key}` in {name}")),
            "{name}: {err}"
        );
        assert!(
            err.trim_end().ends_with(&format!("(line {line_no})")),
            "{name}: {err}"
        );
        assert!(stdout(&checked).is_empty(), "{name}: {}", stdout(&checked));

        let started = site
            .start(Duration::from_secs(30))
            .expect("a refused start must exit, not run");
        assert_eq!(started.status.code(), Some(1), "{name}");
        assert_eq!(stderr(&started), err, "{name}: check and start disagree");
        assert_eq!(before, site.files(), "{name}: a file was written");
    }

    // The issue's own file: two typos, the first reported.
    let site = Site::new(&format!(
        "[daemon]\nlocal_as = 65002\nhold_tme = 30\nbgp_id = \"10.0.0.2\"\n{}\n\
         [[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nimport_default = \"accept\"\n\
         export_default = \"accept\"\nmax_prefixes = 10\n",
        ports()
    ));
    let output = site.check();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("unknown field `hold_tme` in [daemon]"),
        "{}",
        stderr(&output)
    );
}

#[cfg(unix)]
#[test]
fn check_does_not_tighten_the_sidecars_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    let site = Site::new(&format!("{BASE}{}", ports()))
        .with_sidecar("version = 1\n[[peers]]\naddress = \"192.0.2.9\"\nremote_as = 65009\n");
    let sidecar = site.dir.path().join("dynamic_peers.toml");
    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(site.check().status.code(), Some(0));
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sidecar), 0o644);
}

/// #363: `check` and the kernel agree on whether metrics at `::` and health
/// at `127.0.0.1` can share a port. What the kernel does is found by binding
/// the two, not by asking for the setting the daemon reads.
#[cfg(target_os = "linux")]
#[test]
fn check_and_the_kernel_agree_on_an_ipv6_wildcard_beside_an_ipv4_listener() {
    let wildcard = TcpListener::bind("[::]:0").unwrap();
    let port = wildcard.local_addr().unwrap().port();
    let clash = TcpListener::bind(("127.0.0.1", port))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse);
    drop(wildcard);
    let site = Site::new(&format!(
        "{BASE}grpc_port = {}\nbgp_port = {}\nmetrics_port = {port}\nhealth_port = {port}\n\
         metrics_address = \"::\"\n",
        port ^ 1,
        port ^ 2
    ));
    let output = site.check();
    let err = stderr(&output);
    if clash {
        assert_eq!(output.status.code(), Some(1), "{err}");
        assert!(err.contains("[daemon] health_port"), "{err}");
        assert!(err.contains("bindv6only"), "{err}");
    } else {
        assert_eq!(output.status.code(), Some(0), "{err}");
    }
}

#[test]
fn check_wants_exactly_one_file() {
    let none = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg("check")
        .output()
        .unwrap();
    assert_eq!(none.status.code(), Some(1));
    assert!(stderr(&none).contains("usage:"));
    let missing = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .args(["check", "/nonexistent/ironbgpd.toml"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("failed to read"));
}

/// #517: an option is answered or refused as one. Before, each was read as
/// the path of a configuration file. Nothing is read or started for any of
/// them, so a directory with no configuration will do.
#[test]
fn options_are_answered_or_refused_and_never_read_as_a_file() {
    let run = |args: &[&str]| {
        let dir = tempfile::tempdir().unwrap();
        Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    for args in [&["--help"][..], &["-h"], &["check", "--help"]] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(stderr(&output), "", "{args:?}");
        for expected in [
            "ironbgpd <config.toml>",
            "ironbgpd check <config.toml>",
            "sidecar export",
            "sidecar restore",
            "RUST_LOG",
            "--version",
        ] {
            assert!(
                stdout(&output).contains(expected),
                "{args:?}: no {expected:?}"
            );
        }
    }
    for args in [["--version"], ["-V"]] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(
            stdout(&output),
            concat!("ironbgpd ", env!("CARGO_PKG_VERSION"), "\n")
        );
    }
    for args in [&["--bogus"][..], &["check", "--bogus"]] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stdout(&output), "", "{args:?}");
        let err = stderr(&output);
        assert!(err.contains("unknown option '--bogus'"), "{args:?}: {err}");
        assert!(err.contains("usage:"), "{args:?}: {err}");
        assert!(!err.contains("failed to read"), "{args:?}: {err}");
    }
}

/// A valid configuration still starts: the preflight is not a new way to fail.
///
/// The ports are released for the daemon to bind, and another process can
/// take one first. Only an exit the daemon says that caused is repeated.
#[test]
fn a_valid_configuration_starts_and_keeps_running() {
    const ATTEMPTS: usize = 3;
    for attempt in 1..=ATTEMPTS {
        let site = Site::new(&format!("{BASE}{}fib_install = false\n", ports()));
        let Some(exited) = site.start(Duration::from_secs(2)) else {
            return;
        };
        // The daemon logs to stdout.
        let said = format!("{}{}", stdout(&exited), stderr(&exited));
        assert!(
            said.contains("Address already in use") && attempt < ATTEMPTS,
            "the daemon exited on a valid configuration ({:?}):\n{said}",
            exited.status
        );
    }
}

/// #531, the owner's decision: `restart_marker` is required whenever
/// `graceful_restart_time > 0`. `check` and a start refuse the same way,
/// naming the key and the set-up page; without Graceful Restart it is not
/// needed; with it set to a directory that does not exist, or that nobody may
/// write, `check` warns and still accepts.
#[test]
fn graceful_restart_needs_a_restart_marker_and_check_warns_about_its_directory() {
    let gr = format!("{BASE}{}graceful_restart_time = 120\n", ports());
    let site = Site::new(&format!("{gr}{}", peer("192.0.2.1", 65002, "")));
    let checked = site.check();
    assert_eq!(checked.status.code(), Some(1), "{}", stderr(&checked));
    let text = stderr(&checked);
    assert!(
        text.contains("restart_marker")
            && text.contains("is required when graceful_restart_time > 0")
            && text.contains("docs/src/deploy/graceful-restart.md"),
        "{text}"
    );
    let started = site
        .start(Duration::from_secs(30))
        .expect("a refused start must exit, not run");
    assert_eq!(started.status.code(), Some(1));
    assert_eq!(stderr(&started), text, "check and start disagree");

    let site = Site::new(&format!(
        "{BASE}{}{}",
        ports(),
        peer("192.0.2.1", 65002, "")
    ));
    let output = site.check();
    assert_eq!(
        output.status.code(),
        Some(0),
        "without GR: {}",
        stderr(&output)
    );

    let missing = Site::new("");
    let marker = missing.dir.path().join("missing").join("restart-marker");
    let read_only = Site::new("");
    let dir = read_only.dir.path().join("read-only");
    fs::create_dir(&dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
    for (marker, why) in [
        (marker, "does not exist"),
        (dir.join("restart-marker"), "is not writable"),
    ] {
        let site = Site::new(&format!(
            "{gr}restart_marker = \"{}\"\n{}",
            marker.display(),
            peer("192.0.2.1", 65002, "")
        ));
        let output = site.check();
        assert_eq!(output.status.code(), Some(0), "{why}: {}", stderr(&output));
        let all = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            all.contains("restart marker")
                && all.contains(why)
                && all.contains("the service user may differ"),
            "{why}: {all}"
        );
    }
}

/// Codex review on #600: a restart marker at the planned-restart record's
/// path would be removed by every start right after it is read. `check` and a
/// start refuse it the same way, naming the other file.
#[test]
fn a_restart_marker_shared_with_the_planned_restart_record_is_refused_by_both() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("state");
    let site = Site::new(&format!(
        "{BASE}{}graceful_restart_time = 120\nrestart_marker = \"{p}\"\n\
         planned_restart_record = \"{p}\"\n{}",
        ports(),
        peer("192.0.2.1", 65002, ""),
        p = shared.display()
    ));
    let checked = site.check();
    assert_eq!(checked.status.code(), Some(1), "{}", stderr(&checked));
    let text = stderr(&checked);
    assert!(
        text.contains("restart marker") && text.contains("is also the planned-restart record ("),
        "{text}"
    );
    let started = site
        .start(Duration::from_secs(30))
        .expect("a refused start must exit, not run");
    assert_eq!(started.status.code(), Some(1));
    assert_eq!(stderr(&started), text, "check and start disagree");
    assert!(!shared.exists(), "a refused start created nothing");
}

/// #569: a configuration that still asks for the originated-route store is
/// refused by `check` and by a start, in the same words, which name the
/// replacement and never a silent change of what the operator relied on. The
/// store file it left is not touched.
#[test]
fn a_config_that_asks_for_the_removed_store_is_refused_and_told_what_replaces_it() {
    let store_mode = "\"replay\": the first OPEN after a crash";
    let store_path = "Remove this line.";
    for (setting, says) in [
        ("forwarding_state_after_crash = true", store_mode),
        ("forwarding_state_after_crash = \"store\"", store_mode),
        (
            "originated_route_store = \"/var/lib/ironbgpd/originated\"",
            store_path,
        ),
        // With the replacement already set: still not ignored.
        (
            "forwarding_state_after_crash = \"replay\"\noriginated_route_store = \"x\"",
            store_path,
        ),
    ] {
        let site = Site::new(&format!(
            "{BASE}fib_install = false\ngraceful_restart_time = 300\n\
             restart_marker = \"marker\"\nreplay_timeout = 60\nshutdown_mode = \"retain\"\n\
             {setting}\n"
        ));
        let mut store = site.config().into_os_string();
        store.push(".originated");
        fs::write(&store, b"IRONBGP-ORIG\0\x02\x01").unwrap();
        let before = site.files();

        let checked = site.check();
        let text = stderr(&checked);
        assert_eq!(checked.status.code(), Some(1), "{setting}: {text}");
        for part in [
            says,
            "was removed with the originated-route store",
            "(line ",
        ] {
            assert!(text.contains(part), "{setting}: {part:?} not in {text}");
        }
        assert!(!text.contains("expected one of"), "{setting}: {text}");

        let started = site
            .start(Duration::from_secs(30))
            .expect("a refused start must exit, not run");
        assert_eq!(started.status.code(), Some(1), "{setting}");
        assert_eq!(stderr(&started), text, "check and start disagree");
        assert_eq!(site.files(), before, "{setting}: a file was changed");
    }
}

/// The Graceful Restart warnings reach the operator from `check` and from a
/// start, word for word, and refuse neither. The start ends by itself because
/// the test holds its management port, so its log is complete when read.
#[test]
fn check_and_a_start_give_the_same_graceful_restart_warnings() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let [bgp, health] = free_ports();
    let dir = tempfile::tempdir().unwrap();
    let site = Site::new(&format!(
        "{BASE}grpc_port = {}\nbgp_port = {bgp}\nhealth_port = {health}\n\
         fib_install = false\ngraceful_restart_time = 120\nrestart_marker = \"{}\"\n{}",
        taken.local_addr().unwrap().port(),
        dir.path().join("marker").display(),
        peer("192.0.2.1", 65002, "export_default = \"accept\"\n"),
    ));
    let checked = site.check();
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
    assert!(
        stdout(&checked).contains("ok (1 peer, 3 warnings)"),
        "{}",
        stdout(&checked)
    );
    let text = stderr(&checked);
    let warnings: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("warning: "))
        .collect();
    for subject in [
        "[daemon] shutdown_mode: ",
        "[daemon] forwarding_state_after_crash: ",
        "[[peers]] 192.0.2.1 connect_retry_time: ",
    ] {
        assert_eq!(
            warnings.iter().filter(|w| w.starts_with(subject)).count(),
            1,
            "{subject}: {text}"
        );
    }

    let started = site
        .start(Duration::from_secs(30))
        .expect("the start must fail on the taken management port");
    let log = stdout(&started);
    assert!(log.contains("ironbgpd exiting"), "{log}");
    for warning in warnings {
        assert!(log.contains(warning), "not logged: {warning}\n{log}");
    }
}

/// A file another version left (ADR-116) stops both `check` and a start,
/// which name its version, and neither changes it. So `check` with the binary
/// about to be started, an older one included, tells before the running one is
/// stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_file_of_a_later_version_is_refused_by_both_and_left_alone() {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let namespace = fs::read_link("/proc/self/ns/net").unwrap();
    // This boot's, so the routes it names could still be in the kernel.
    let journal = |version: u32| {
        format!(
            "ironbgp-fib-journal {version} {} {}\n+ 9999 20 192.0.2.0 24 blackhole\n",
            boot.trim(),
            namespace.display()
        )
    };
    for (file, text, says) in [
        (
            "dynamic_peers.toml",
            "version = 99\npeers = []\n".to_owned(),
            "format version 99 is newer",
        ),
        (
            "ironbgpd.toml.fib-journal",
            journal(2),
            "it is in format version 2",
        ),
        // Not to be read as version 1 with something after it.
        (
            "ironbgpd.toml.fib-journal",
            journal(10),
            "it is in format version 10",
        ),
    ] {
        let site = Site::new(&format!(
            "{BASE}{}fib_table = 9999\nnext_hop_table = 254\n",
            ports()
        ));
        fs::write(site.dir.path().join(file), text).unwrap();
        let before = site.files();

        let checked = site.check();
        assert_eq!(
            checked.status.code(),
            Some(1),
            "{says}: {}",
            stdout(&checked)
        );
        assert!(stderr(&checked).contains(says), "{}", stderr(&checked));

        let started = site
            .start(Duration::from_secs(5))
            .unwrap_or_else(|| panic!("started on a file of another version: {says}"));
        assert_ne!(started.status.code(), Some(0));
        assert!(stderr(&started).contains(says), "{}", stderr(&started));
        assert_eq!(site.files(), before, "{says}");
    }
}
