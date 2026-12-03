//! Subnets for the tests' Docker networks (#361).
//!
//! A test that gives its containers fixed addresses needs its network's
//! subnet before either container starts, and tests run at once in separate
//! processes. A subnet is reserved by creating the network on it: Docker
//! refuses a subnet that overlaps another network's, whichever process or run
//! made that one, so its refusal is the cross-process lock and nothing is
//! coordinated here. Only that refusal is answered by trying another subnet,
//! a bounded number of times; any other error is returned at once with
//! Docker's message. The subnet is released when the network is removed
//! ([`crate::DockerNetwork`]'s `Drop`).

use std::{
    hash::{BuildHasher as _, Hasher as _},
    net::{Ipv4Addr, Ipv6Addr},
};

/// What Docker says when a requested subnet overlaps another network's.
pub const OVERLAP: &str = "Pool overlaps with other one on this address space";

/// How many subnets one network creation tries at most.
pub const ATTEMPTS: u32 = 32;

/// Sets the first subnet tried, as an index into the pool, instead of a
/// random one. For tests of this module, which make several processes start
/// from the same subnet.
pub const START_VARIABLE: &str = "PATHVECTOR_E2E_SUBNET_START";

/// A set of subnets that test networks are created on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubnetPool {
    /// `a.b.X.0/24`: 256 subnets.
    Octet3 { a: u8, b: u8 },
    /// `a.X.Y.0/24`: 65,536 subnets.
    Octets23 { a: u8 },
    /// `fd00:X::/48`: 65,536 IPv6 subnets.
    Ula48,
}

impl SubnetPool {
    /// The TCP MD5 harnesses.
    pub const MD5: Self = Self::Octet3 { a: 172, b: 29 };
    /// The FIB harness.
    pub const FIB: Self = Self::Octet3 { a: 172, b: 30 };
    /// The BIRD and FRR harnesses. They used to take two halves of one
    /// permutation of it, which did not keep them apart; Docker now does.
    pub const INTEROP: Self = Self::Octet3 { a: 172, b: 31 };
    /// The confederation harness.
    pub const CONFEDERATION: Self = Self::Octet3 { a: 172, b: 32 };
    /// Every other IPv4 harness.
    pub const TEN: Self = Self::Octets23 { a: 10 };
    /// The IPv6 harnesses.
    pub const ULA: Self = Self::Ula48;

    /// How many subnets the pool has.
    #[must_use]
    pub const fn len(self) -> u32 {
        match self {
            Self::Octet3 { .. } => 1 << 8,
            Self::Octets23 { .. } | Self::Ula48 => 1 << 16,
        }
    }

    /// Never: every pool has subnets.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        false
    }

    /// The subnet at `index`, modulo the pool's size.
    #[must_use]
    pub fn get(self, index: u32) -> Subnet {
        let index = index % self.len();
        let [_, _, hi, lo] = index.to_be_bytes();
        match self {
            Self::Octet3 { a, b } => Subnet::V4([a, b, lo]),
            Self::Octets23 { a } => Subnet::V4([a, hi, lo]),
            Self::Ula48 => Subnet::V6(u16::from_be_bytes([hi, lo])),
        }
    }

    /// The index of `subnet` in the pool, the inverse of [`SubnetPool::get`];
    /// `None` if it is not one of the pool's.
    #[must_use]
    pub fn index_of(self, subnet: Subnet) -> Option<u32> {
        match (self, subnet) {
            (Self::Octet3 { a, b }, Subnet::V4([x, y, c])) if (x, y) == (a, b) => {
                Some(u32::from(c))
            }
            (Self::Octets23 { a }, Subnet::V4([x, hi, lo])) if x == a => {
                Some(u32::from(u16::from_be_bytes([hi, lo])))
            }
            (Self::Ula48, Subnet::V6(x)) => Some(u32::from(x)),
            _ => None,
        }
    }

    /// Whether the pool is IPv6.
    #[must_use]
    pub const fn is_ipv6(self) -> bool {
        matches!(self, Self::Ula48)
    }
}

/// The subnet a network was created on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subnet {
    /// `a.b.c.0/24`.
    V4([u8; 3]),
    /// `fd00:X::/48`.
    V6(u16),
}

impl Subnet {
    /// As `docker network create --subnet` takes it.
    #[must_use]
    pub fn cidr(self) -> String {
        match self {
            Self::V4([a, b, c]) => format!("{a}.{b}.{c}.0/24"),
            Self::V6(x) => format!("fd00:{x:x}::/48"),
        }
    }

    /// Host `n` of an IPv4 subnet.
    ///
    /// # Panics
    ///
    /// If the subnet is IPv6.
    #[must_use]
    pub fn host(self, n: u8) -> Ipv4Addr {
        match self {
            Self::V4([a, b, c]) => Ipv4Addr::new(a, b, c, n),
            Self::V6(_) => panic!("{} is not IPv4", self.cidr()),
        }
    }

    /// [`Subnet::host`] as text, as the configs take it.
    #[must_use]
    pub fn host_str(self, n: u8) -> String {
        self.host(n).to_string()
    }

    /// Address `::n` of an IPv6 subnet.
    ///
    /// # Panics
    ///
    /// If the subnet is IPv4.
    #[must_use]
    pub fn host_v6(self, n: u16) -> Ipv6Addr {
        match self {
            Self::V6(x) => Ipv6Addr::new(0xfd00, x, 0, 0, 0, 0, 0, n),
            Self::V4(_) => panic!("{} is not IPv6", self.cidr()),
        }
    }
}

/// The index of the first subnet to try: [`START_VARIABLE`] if set, or a
/// random one, so that processes starting at once mostly try different
/// subnets first.
///
/// # Panics
///
/// If [`START_VARIABLE`] is set and not a number.
#[must_use]
pub fn first_index() -> u32 {
    if let Ok(start) = std::env::var(START_VARIABLE) {
        return start
            .parse()
            .unwrap_or_else(|_| panic!("{START_VARIABLE}={start:?} is not a number"));
    }
    // Keyed from the OS's randomness per process, and differently per call.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    #[allow(clippy::cast_possible_truncation)]
    let index = hasher.finish() as u32;
    index
}

/// Creates something on a subnet of `pool`, starting at index `start` and
/// moving on to the next subnet only when `create` is refused with Docker's
/// [`OVERLAP`] message, at most [`ATTEMPTS`] times (or the pool's size).
///
/// `create` returns Docker's error output on failure.
///
/// # Errors
///
/// Any other refusal, at once, with the subnet and Docker's message; or every
/// subnet tried overlapping, naming them and Docker's last message.
pub fn allocate<T>(
    pool: SubnetPool,
    start: u32,
    mut create: impl FnMut(Subnet) -> Result<T, String>,
) -> Result<(Subnet, T), String> {
    let attempts = ATTEMPTS.min(pool.len());
    let mut overlapping = Vec::new();
    let mut last = String::new();
    for k in 0..attempts {
        let subnet = pool.get(start.wrapping_add(k));
        match create(subnet) {
            Ok(created) => return Ok((subnet, created)),
            Err(e) if e.contains(OVERLAP) => {
                overlapping.push(subnet.cidr());
                last = e;
            }
            Err(e) => return Err(format!("subnet {}: {}", subnet.cidr(), e.trim())),
        }
    }
    Err(format!(
        "each of {attempts} subnets tried overlaps another network ({}); Docker said: {}",
        overlapping.join(", "),
        last.trim()
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };

    use super::*;

    const REFUSED: &str = "Error response from daemon: invalid pool request: Pool overlaps with other one on this \
         address space";

    #[test]
    fn subnets_are_written_as_docker_takes_them() {
        assert_eq!(SubnetPool::MD5.get(7).cidr(), "172.29.7.0/24");
        assert_eq!(SubnetPool::MD5.get(256 + 7), SubnetPool::MD5.get(7));
        assert_eq!(SubnetPool::TEN.get(0x0102).cidr(), "10.1.2.0/24");
        assert_eq!(SubnetPool::ULA.get(0xbeef).cidr(), "fd00:beef::/48");
        assert_eq!(SubnetPool::FIB.get(9).host_str(3), "172.30.9.3");
        assert_eq!(
            SubnetPool::ULA.get(0x12).host_v6(0x10).to_string(),
            "fd00:12::10"
        );
    }

    #[test]
    fn index_of_inverts_get() {
        for pool in [SubnetPool::MD5, SubnetPool::TEN, SubnetPool::ULA] {
            for i in [0, 1, 255, pool.len() - 1] {
                assert_eq!(pool.index_of(pool.get(i)), Some(i), "{pool:?} {i}");
            }
        }
        assert_eq!(SubnetPool::MD5.index_of(SubnetPool::FIB.get(3)), None);
        assert_eq!(SubnetPool::TEN.index_of(SubnetPool::ULA.get(3)), None);
    }

    #[test]
    fn every_subnet_of_a_pool_is_distinct() {
        for pool in [SubnetPool::MD5, SubnetPool::TEN, SubnetPool::ULA] {
            let all: BTreeSet<_> = (0..pool.len()).map(|i| pool.get(i)).collect();
            assert_eq!(all.len(), pool.len() as usize, "{pool:?}");
        }
    }

    /// Docker as the lock: a set of the subnets that networks are on, which
    /// refuses one already in it as Docker does.
    #[derive(Clone, Default)]
    struct FakeDocker(Arc<Mutex<BTreeSet<Subnet>>>);

    impl FakeDocker {
        fn create(&self, subnet: Subnet) -> Result<Subnet, String> {
            if self.0.lock().unwrap().insert(subnet) {
                Ok(subnet)
            } else {
                Err(REFUSED.to_owned())
            }
        }
    }

    /// A subnet already taken, by another test or a network left from an
    /// earlier run, is passed over rather than failing the test.
    #[test]
    fn an_overlapping_subnet_is_passed_over() {
        let docker = FakeDocker::default();
        docker.create(SubnetPool::FIB.get(5)).unwrap();
        docker.create(SubnetPool::FIB.get(6)).unwrap();
        let (subnet, _) = allocate(SubnetPool::FIB, 5, |s| docker.create(s)).unwrap();
        assert_eq!(subnet, SubnetPool::FIB.get(7));
    }

    /// Many creators starting from the same subnet at once, as test processes
    /// can, each end up with a subnet of its own.
    #[test]
    fn creators_starting_together_get_distinct_subnets() {
        let docker = FakeDocker::default();
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let docker = docker.clone();
                std::thread::spawn(move || {
                    allocate(SubnetPool::INTEROP, 250, |s| docker.create(s))
                        .unwrap()
                        .0
                })
            })
            .collect();
        let got: BTreeSet<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(got.len(), 16);
        // It wraps around the end of the pool.
        assert!(got.contains(&SubnetPool::INTEROP.get(0)), "{got:?}");
    }

    #[test]
    fn any_other_refusal_is_returned_at_once_with_dockers_message() {
        let mut tries = 0;
        let e = allocate(SubnetPool::TEN, 0, |_| -> Result<(), String> {
            tries += 1;
            Err("Error response from daemon: network with name x already exists\n".to_owned())
        })
        .unwrap_err();
        assert_eq!(tries, 1);
        assert_eq!(
            e,
            "subnet 10.0.0.0/24: Error response from daemon: network with name x already exists"
        );
    }

    #[test]
    fn exhaustion_names_the_subnets_and_dockers_message() {
        let mut tries = 0;
        let e = allocate(SubnetPool::MD5, 254, |_| -> Result<(), String> {
            tries += 1;
            Err(REFUSED.to_owned())
        })
        .unwrap_err();
        assert_eq!(tries, ATTEMPTS);
        assert!(
            e.starts_with("each of 32 subnets tried overlaps another network (172.29.254.0/24, ")
                && e.contains("172.29.0.0/24")
                && e.ends_with(REFUSED),
            "{e}"
        );
    }

    #[test]
    fn the_first_subnet_varies() {
        let starts: BTreeSet<u32> = (0..8).map(|_| first_index()).collect();
        assert!(starts.len() > 1, "{starts:?}");
    }
}
