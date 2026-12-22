//! Making the capabilities this process is permitted effective.
//!
//! The container image runs the daemon as a user other than root and gives
//! its binary `CAP_NET_BIND_SERVICE` and `CAP_NET_ADMIN` as file capabilities
//! in the permitted set only (`setcap cap_net_admin,cap_net_bind_service=p`,
//! #239). At execve(2) the process gains each of them that the container
//! runtime left in its bounding set, in its permitted set but not in its
//! effective set: capabilities(7), "Transformation of capabilities during
//! `execve()`", gives `P'(permitted) = (P(inheritable) & F(inheritable)) |
//! (F(permitted) & P(bounding)) | P'(ambient)` and `P'(effective) =
//! F(effective) ? P'(permitted) : P'(ambient)`. [`raise`] then makes them
//! effective, which capset(2) allows for any capability in the permitted set
//! (it refuses only "to set a capability in the effective set that is not in
//! the permitted set").
//!
//! The file's effective bit would make them effective without this, but
//! capabilities(7), "Safety checking for capability-dumb binaries", says of
//! such a file: "If the process did not obtain the full set of file permitted
//! capabilities, then execve(2) fails with the error EPERM." A container
//! started without `--cap-add=NET_ADMIN`, which a daemon with `fib_install =
//! false` does not need, could then not start at all.
//!
//! Capabilities belong to a thread ("capabilities are a per-thread
//! attribute"), and a thread starts with those of the thread that created it.
//! [`raise`] changes only the calling thread, so it must run before any other
//! thread starts.
//!
//! Running as root, or with the capabilities given as ambient capabilities
//! (systemd's `AmbientCapabilities=`), they are effective already and
//! [`raise`] changes nothing.

use std::io;

/// A capability the daemon can use. The numbers are the kernel's
/// (`include/uapi/linux/capability.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// `CAP_NET_BIND_SERVICE` (10): bind a port below
    /// `net.ipv4.ip_unprivileged_port_start` (1024 unless changed), such as
    /// BGP's 179.
    NetBindService,
    /// `CAP_NET_ADMIN` (12): change the kernel's routing tables over
    /// rtnetlink (`fib_install = true`).
    NetAdmin,
}

impl Capability {
    /// The kernel's number for it.
    #[must_use]
    pub const fn number(self) -> u32 {
        match self {
            Self::NetBindService => 10,
            Self::NetAdmin => 12,
        }
    }

    /// Its name, as capabilities(7) spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NetBindService => "CAP_NET_BIND_SERVICE",
            Self::NetAdmin => "CAP_NET_ADMIN",
        }
    }

    const fn bit(self) -> u64 {
        1 << self.number()
    }
}

/// A thread's three capability sets, one bit per capability number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilitySets {
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
}

impl CapabilitySets {
    /// Whether `capability` is in the effective set.
    #[must_use]
    pub const fn is_effective(&self, capability: Capability) -> bool {
        self.effective & capability.bit() != 0
    }

    /// The sets with every capability of `wanted` that is permitted made
    /// effective, and nothing else changed. A capability that is not
    /// permitted stays out: capset(2) could not add it.
    #[must_use]
    pub fn raised(self, wanted: &[Capability]) -> Self {
        let wanted = wanted.iter().fold(0, |bits, c| bits | c.bit());
        Self {
            effective: self.effective | (wanted & self.permitted),
            ..self
        }
    }
}

/// Makes each capability of `wanted` that this thread is permitted
/// effective, and returns its sets afterwards. Call it before any other
/// thread starts (see the [module documentation](self)).
///
/// # Errors
///
/// [`io::ErrorKind::Unsupported`] on a build other than Linux; otherwise the
/// error of capget(2) or capset(2). Nothing is changed when capget fails.
pub fn raise(wanted: &[Capability]) -> io::Result<CapabilitySets> {
    let now = current()?;
    let raised = now.raised(wanted);
    if raised != now {
        set(raised)?;
    }
    current()
}

/// This thread's capability sets (capget(2)).
///
/// # Errors
///
/// [`io::ErrorKind::Unsupported`] on a build other than Linux; otherwise the
/// error of capget(2).
pub fn current() -> io::Result<CapabilitySets> {
    #[cfg(target_os = "linux")]
    {
        linux::get()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(unsupported())
    }
}

fn set(sets: CapabilitySets) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::set(sets)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = sets;
        Err(unsupported())
    }
}

#[cfg(not(target_os = "linux"))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "process capabilities are only read and raised on Linux",
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;

    use linux_raw_sys::general::{
        __user_cap_data_struct, __user_cap_header_struct, _LINUX_CAPABILITY_U32S_3,
        _LINUX_CAPABILITY_VERSION_3,
    };

    use super::CapabilitySets;

    // Version 3 takes two data structs, the low and the high 32
    // capabilities; the kernel reads and writes exactly that many.
    const WORDS: usize = 2;
    const _: () = assert!(_LINUX_CAPABILITY_U32S_3 as usize == WORDS);
    const _: () = assert!(std::mem::size_of::<__user_cap_data_struct>() == 12);
    const _: () = assert!(std::mem::size_of::<__user_cap_header_struct>() == 8);

    fn header() -> __user_cap_header_struct {
        // pid 0: the calling thread.
        __user_cap_header_struct {
            version: _LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        }
    }

    pub(super) fn get() -> io::Result<CapabilitySets> {
        let mut header = header();
        let mut data = [__user_cap_data_struct {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; WORDS];
        // SAFETY: `header` is a valid version 3 header, and for version 3
        // capget(2) writes `_LINUX_CAPABILITY_U32S_3` (2, asserted above)
        // data structs through the second pointer, which points at an array
        // of exactly that many.
        let ret = unsafe { libc::syscall(libc::SYS_capget, &raw mut header, data.as_mut_ptr()) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        let join = |low: u32, high: u32| u64::from(low) | (u64::from(high) << 32);
        Ok(CapabilitySets {
            effective: join(data[0].effective, data[1].effective),
            permitted: join(data[0].permitted, data[1].permitted),
            inheritable: join(data[0].inheritable, data[1].inheritable),
        })
    }

    pub(super) fn set(sets: CapabilitySets) -> io::Result<()> {
        let mut header = header();
        let word = |bits: u64, i: usize| {
            u32::try_from((bits >> (32 * i)) & u64::from(u32::MAX)).expect("masked to 32 bits")
        };
        let data: [__user_cap_data_struct; WORDS] =
            std::array::from_fn(|i| __user_cap_data_struct {
                effective: word(sets.effective, i),
                permitted: word(sets.permitted, i),
                inheritable: word(sets.inheritable, i),
            });
        // SAFETY: `header` is a valid version 3 header, and for version 3
        // capset(2) reads `_LINUX_CAPABILITY_U32S_3` (2, asserted above) data
        // structs from the second pointer, which points at an array of
        // exactly that many. The kernel only reads them.
        let ret = unsafe { libc::syscall(libc::SYS_capset, &raw mut header, data.as_ptr()) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NET_ADMIN: u64 = 1 << 12;
    const NET_BIND_SERVICE: u64 = 1 << 10;
    // CAP_BPF (39), in the second word, and CAP_SYS_ADMIN (21).
    const BPF: u64 = 1 << 39;
    const SYS_ADMIN: u64 = 1 << 21;

    /// The numbers are the kernel's, read from its UAPI header rather than
    /// from this file.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_numbers_are_the_kernels() {
        use linux_raw_sys::general::{CAP_NET_ADMIN, CAP_NET_BIND_SERVICE};
        assert_eq!(Capability::NetAdmin.number(), CAP_NET_ADMIN);
        assert_eq!(Capability::NetBindService.number(), CAP_NET_BIND_SERVICE);
    }

    #[test]
    fn a_permitted_capability_becomes_effective() {
        let sets = CapabilitySets {
            effective: 0,
            permitted: NET_ADMIN | NET_BIND_SERVICE,
            inheritable: 0,
        };
        let raised = sets.raised(&[Capability::NetBindService, Capability::NetAdmin]);
        assert_eq!(
            raised,
            CapabilitySets {
                effective: NET_ADMIN | NET_BIND_SERVICE,
                ..sets
            }
        );
        assert!(raised.is_effective(Capability::NetAdmin));
    }

    /// capset(2) refuses to make effective what is not permitted, so the
    /// plan never asks it to: a container without `--cap-add=NET_ADMIN`.
    #[test]
    fn a_capability_that_is_not_permitted_stays_out() {
        let sets = CapabilitySets {
            effective: 0,
            permitted: NET_BIND_SERVICE,
            inheritable: 0,
        };
        let raised = sets.raised(&[Capability::NetBindService, Capability::NetAdmin]);
        assert_eq!(raised.effective, NET_BIND_SERVICE);
        assert!(!raised.is_effective(Capability::NetAdmin));
    }

    /// Only what is asked for is raised; whatever else the thread holds, in
    /// either word, is left as it was.
    #[test]
    fn nothing_else_changes() {
        let sets = CapabilitySets {
            effective: BPF,
            permitted: BPF | SYS_ADMIN | NET_ADMIN,
            inheritable: SYS_ADMIN,
        };
        let raised = sets.raised(&[Capability::NetAdmin]);
        assert_eq!(
            raised,
            CapabilitySets {
                effective: BPF | NET_ADMIN,
                permitted: BPF | SYS_ADMIN | NET_ADMIN,
                inheritable: SYS_ADMIN,
            }
        );
        assert_eq!(sets.raised(&[]), sets);
    }

    /// Against the running kernel, with whatever this test process holds:
    /// afterwards each capability asked for is effective exactly when it is
    /// permitted, and the permitted and inheritable sets are unchanged.
    /// Unprivileged in CI, so nothing is permitted and nothing changes; as
    /// root, everything is effective already.
    #[cfg(target_os = "linux")]
    #[test]
    fn raising_on_this_kernel_makes_effective_exactly_what_is_permitted() {
        let before = current().expect("capget");
        let wanted = [Capability::NetBindService, Capability::NetAdmin];
        let after = std::thread::spawn(move || raise(&wanted).expect("raise"))
            .join()
            .expect("the raising thread");
        for c in wanted {
            assert_eq!(
                after.is_effective(c),
                before.permitted & c.bit() != 0,
                "{}",
                c.name()
            );
        }
        assert_eq!(after.permitted, before.permitted);
        assert_eq!(after.inheritable, before.inheritable);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn other_systems_report_unsupported() {
        assert_eq!(
            raise(&[Capability::NetAdmin]).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
