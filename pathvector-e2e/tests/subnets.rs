//! #361: the subnets of test networks, allocated across processes by Docker
//! itself (`pathvector_e2e::subnet`). These need Docker but no image.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    time::{Duration, Instant},
};

use pathvector_e2e::{DockerNetwork, SubnetPool, alloc_test_id, subnet};

/// Set in the processes that [`Allocators`] starts, which run
/// [`allocating_process`]: the file to write the network's subnet to.
///
/// A file, not the child's stdout: libtest decorates what a test prints (with
/// one test thread its default format puts `test allocating_process ... ` on
/// the same line), so a parser of that output depends on libtest's format.
const OUT: &str = "PATHVECTOR_E2E_SUBNET_OUT";
/// What a child also prints before its subnet, for its log.
const SUBNET: &str = "SUBNET ";
/// How long the parent waits for every child's subnet, and then for the
/// children to exit.
const WAIT: Duration = Duration::from_secs(60);

fn network_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["network", "inspect", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("docker")
        .success()
}

/// Not a test of its own: in a child process, creates a network, writes its
/// subnet to the file [`OUT`] names, and keeps it until its stdin closes.
#[test]
fn allocating_process() {
    let Some(out) = std::env::var_os(OUT) else {
        return;
    };
    let name = format!("pathvector-subnet-test-{}", alloc_test_id());
    let network = DockerNetwork::create_in(name, SubnetPool::FIB);
    let cidr = network.subnet().cidr();
    println!("{SUBNET}{cidr}");
    // Whole or not at all: the parent reads it as soon as it exists.
    let out = PathBuf::from(out);
    let partial = out.with_extension("partial");
    std::fs::write(&partial, &cidr).unwrap();
    std::fs::rename(&partial, &out).unwrap();
    let _ = std::io::stdin().read_line(&mut String::new());
}

/// Child processes running [`allocating_process`]. Dropping them closes their
/// stdin, so that each removes its network, and kills any still running after
/// [`WAIT`].
struct Allocators {
    dir: tempfile::TempDir,
    children: Vec<(Child, Option<ChildStdin>)>,
}

impl Allocators {
    /// Starts `n` children, each trying the pool's subnet at `start` first.
    /// `env` is set in them last; `format` is libtest's `--format`.
    fn start(n: usize, start: u32, format: &str, env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let children = (0..n)
            .map(|i| {
                let log = std::fs::File::create(dir.path().join(format!("{i}.log"))).unwrap();
                let mut command = Command::new(std::env::current_exe().unwrap());
                command.args([
                    "--exact",
                    "allocating_process",
                    "--nocapture",
                    "--test-threads=1",
                    &format!("--format={format}"),
                ]);
                // Nothing of the parent's test runner reaches the child.
                command.env_remove("RUST_TEST_THREADS");
                for (key, _) in std::env::vars_os() {
                    if key.to_string_lossy().starts_with("NEXTEST") {
                        command.env_remove(key);
                    }
                }
                command
                    .env(OUT, dir.path().join(format!("{i}.subnet")))
                    .env(subnet::START_VARIABLE, start.to_string())
                    .envs(env.iter().copied())
                    .stdin(Stdio::piped())
                    .stdout(log.try_clone().unwrap())
                    .stderr(log);
                let mut child = command.spawn().unwrap();
                let stdin = child.stdin.take();
                (child, stdin)
            })
            .collect();
        Self { dir, children }
    }

    fn log(&self, i: usize) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{i}.log"))).unwrap_or_default()
    }

    fn logs(&self) -> String {
        (0..self.children.len())
            .map(|i| format!("--- child {i}:\n{}", self.log(i)))
            .collect::<Vec<_>>()
            .concat()
    }

    /// Each child's subnet, once all have one. Fails, with what the children
    /// said, if one exits first or [`WAIT`] passes.
    fn subnets(&mut self) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let read = |i: usize| -> Option<String> {
                std::fs::read_to_string(self.dir.path().join(format!("{i}.subnet"))).ok()
            };
            let got: Vec<_> = (0..self.children.len()).map(read).collect();
            if got.iter().all(Option::is_some) {
                return got.into_iter().flatten().collect();
            }
            let mut exited = None;
            for (i, (child, _)) in self.children.iter_mut().enumerate() {
                if got[i].is_none() && child.try_wait().unwrap().is_some() {
                    exited = Some(i);
                }
            }
            assert!(
                exited.is_none(),
                "child {exited:?} exited without a subnet:\n{}",
                self.logs()
            );
            assert!(
                Instant::now() < deadline,
                "not every child had a subnet within {WAIT:?}:\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Releases the children and checks that each exited successfully.
    fn finish(mut self) {
        let statuses = self.release();
        for (i, status) in statuses.iter().enumerate() {
            assert!(
                status.is_some_and(|s| s.success()),
                "child {i} ended {status:?}:\n{}",
                self.logs()
            );
        }
    }

    /// Closes the children's stdin and waits for them, killing any still
    /// running after [`WAIT`].
    fn release(&mut self) -> Vec<Option<std::process::ExitStatus>> {
        for (_, stdin) in &mut self.children {
            drop(stdin.take());
        }
        let deadline = Instant::now() + WAIT;
        self.children
            .iter_mut()
            .map(|(child, _)| {
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break Some(status);
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
            .collect()
    }
}

impl Drop for Allocators {
    fn drop(&mut self) {
        self.release();
    }
}

/// Several OS processes start from the same subnet at once. Each must end up
/// with a network on a subnet of its own: Docker's refusal of an overlap is
/// the only coordination between them.
#[test]
fn processes_starting_together_get_distinct_subnets() {
    const PROCESSES: usize = 6;
    let mut children = Allocators::start(PROCESSES, subnet::first_index(), "terse", &[]);
    let subnets = children.subnets();
    // Released only once every subnet is known.
    children.finish();

    let distinct: BTreeSet<_> = subnets.iter().collect();
    assert_eq!(distinct.len(), PROCESSES, "{subnets:?}");
}

/// The review finding on the first version of the test above: run with one
/// test thread, libtest's default format prints `test allocating_process ... `
/// on the line the child's subnet is printed on, so a parent that looked for a
/// line starting with [`SUBNET`] never found it and waited for ever. The
/// subnet now comes through a file, which libtest does not touch.
#[test]
fn a_child_with_one_test_thread_still_reports_its_subnet() {
    let mut child = Allocators::start(
        1,
        subnet::first_index(),
        "pretty",
        &[("RUST_TEST_THREADS", "1")],
    );
    let subnets = child.subnets();
    let log = child.log(0);
    child.finish();

    assert!(
        log.contains(&format!("{SUBNET}{}", subnets[0])),
        "the child printed its subnet:\n{log}"
    );
    // What the old parser looked for is not there.
    assert!(
        !log.lines().any(|line| line.starts_with(SUBNET)),
        "libtest no longer decorates the line, so this no longer tests the finding:\n{log}"
    );
}

/// A network holds its subnet until it is removed: another network asked for
/// the same subnet is put on another one, and once the first is removed its
/// subnet can be had again.
///
/// Every check is made against the subnet a network was actually given, not
/// the candidate it was started on: another test or a network left from an
/// earlier run can hold any candidate. To make sure of that, the first network
/// is always started on a candidate that a blocking network holds.
#[test]
fn a_subnet_is_held_until_its_network_is_removed() {
    let name = |what: &str| format!("pathvector-subnet-{what}-{}", alloc_test_id());
    let pool = SubnetPool::ULA;
    let index = |network: &DockerNetwork| pool.index_of(network.subnet()).unwrap();

    let blocker = DockerNetwork::create_in(name("blocker"), pool);
    let first_name = name("first");
    let first = DockerNetwork::create_in_from(first_name.clone(), pool, index(&blocker));
    let taken = first.subnet();
    assert_ne!(taken, blocker.subnet(), "two networks on one subnet");

    let second = DockerNetwork::create_in_from(name("second"), pool, index(&first));
    assert_ne!(second.subnet(), taken, "the subnet was not held");

    let start = index(&first);
    drop(first);
    assert!(!network_exists(&first_name), "the network was left");
    let third = DockerNetwork::create_in_from(name("third"), pool, start);
    assert_eq!(third.subnet(), taken, "the subnet was not released");
}
