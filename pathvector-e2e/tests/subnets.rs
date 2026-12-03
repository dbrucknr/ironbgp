//! #361: the subnets of test networks, allocated across processes by Docker
//! itself (`pathvector_e2e::subnet`). These need Docker but no image.

use std::{
    collections::BTreeSet,
    io::{BufRead as _, BufReader},
    process::{Command, Stdio},
};

use pathvector_e2e::{DockerNetwork, SubnetPool, alloc_test_id, subnet};

/// Set in the processes [`processes_starting_together_get_distinct_subnets`]
/// starts, which run [`allocating_process`].
const CHILD: &str = "PATHVECTOR_E2E_SUBNET_CHILD";
/// What a child prints before its subnet.
const SUBNET: &str = "SUBNET ";

fn network_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["network", "inspect", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("docker")
        .success()
}

/// Not a test of its own: in a child process, creates a network, prints its
/// subnet, and keeps it until its stdin closes.
#[test]
fn allocating_process() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let name = format!("pathvector-subnet-test-{}", alloc_test_id());
    let network = DockerNetwork::create_in(name, SubnetPool::FIB);
    println!("{SUBNET}{}", network.subnet().cidr());
    let _ = std::io::stdin().read_line(&mut String::new());
}

/// Several OS processes start from the same subnet at once. Each must end up
/// with a network on a subnet of its own: Docker's refusal of an overlap is
/// the only coordination between them.
#[test]
fn processes_starting_together_get_distinct_subnets() {
    const PROCESSES: usize = 6;
    let start = subnet::first_index().to_string();
    let mut children: Vec<_> = (0..PROCESSES)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "allocating_process", "--nocapture"])
                .env(CHILD, "1")
                .env(subnet::START_VARIABLE, &start)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();

    let mut outputs: Vec<_> = children
        .iter_mut()
        .map(|child| BufReader::new(child.stdout.take().unwrap()).lines())
        .collect();
    let subnets: Vec<String> = outputs
        .iter_mut()
        .map(|lines| {
            lines
                .map_while(Result::ok)
                .find_map(|line| line.strip_prefix(SUBNET).map(str::to_owned))
                .expect("a child created no network")
        })
        .collect();
    // Release them all only once every subnet is known.
    for child in &mut children {
        drop(child.stdin.take());
    }
    for (mut child, lines) in children.into_iter().zip(outputs) {
        // The rest of what it says, so that it is not writing to a closed pipe.
        lines.for_each(drop);
        assert!(child.wait().unwrap().success());
    }

    let distinct: BTreeSet<_> = subnets.iter().collect();
    assert_eq!(distinct.len(), PROCESSES, "{subnets:?}");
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
