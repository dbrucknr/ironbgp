//! The record of which kernel routes are this daemon's, kept across restarts.
//!
//! `RTPROT_BGP` says a BGP speaker added a route, not which one. So that a
//! restarted daemon can remove what it left behind, and nothing else, every
//! route is written here before the kernel is asked for it (a
//! [`RouteLedger`]). At the next start exactly the recorded routes are removed
//! (issue #61).
//!
//! The record only has to survive the process: the routes themselves do not
//! survive a reboot or their network namespace, and a record made in another
//! boot or namespace is discarded. It is therefore written but never synced.
//!
//! One line per change, `+` for a route now held and `-` for one given up; the
//! file is rewritten when it has grown well past what it holds.

use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use pathvector_sys::{
    Forwarding, OwnedRoute, RouteLedger,
    fib::{ImmediateNextHop, InterfaceIndex},
};

const HEADER: &str = "pathvector-fib-journal 1";

/// Rewrite once the file has this many lines and four times what it holds.
const COMPACT_AFTER: usize = 10_000;

/// Where the kernel's routes live: another boot or network namespace has none
/// of them.
pub(crate) fn kernel_scope() -> String {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let namespace = fs::read_link("/proc/self/ns/net")
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!("{} {namespace}", boot.trim())
}

/// A [`RouteLedger`] in a file.
pub(crate) struct FibJournal {
    path: PathBuf,
    header: String,
    state: Mutex<State>,
}

struct State {
    file: File,
    lines: usize,
    held: usize,
    /// Set once a write has failed, so it is reported once.
    failed: bool,
}

impl FibJournal {
    /// Opens the journal at `path` for `scope` and returns it with the routes
    /// a previous run recorded and did not give up.
    pub(crate) fn open(path: &Path, scope: &str) -> io::Result<(Self, Vec<OwnedRoute>)> {
        let header = format!("{HEADER} {scope}");
        let left_behind: Vec<OwnedRoute> = match fs::read_to_string(path) {
            Ok(text) => replay(&text, &header),
            Err(e) if e.kind() == io::ErrorKind::NotFound => HashSet::new(),
            Err(e) => return Err(e),
        }
        .into_iter()
        .collect();
        let file = rewrite(path, &header, left_behind.iter())?;
        let journal = Self {
            path: path.to_owned(),
            header,
            state: Mutex::new(State {
                file,
                lines: left_behind.len(),
                held: left_behind.len(),
                failed: false,
            }),
        };
        Ok((journal, left_behind))
    }

    fn append(&self, sign: char, route: &OwnedRoute) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let line = format!("{sign} {}\n", encode(route));
        let mut result = state.file.write_all(line.as_bytes());
        state.lines += 1;
        state.held = if sign == '+' {
            state.held + 1
        } else {
            state.held.saturating_sub(1)
        };
        if result.is_ok() && state.lines > COMPACT_AFTER && state.lines / 4 > state.held {
            result = self.compact(&mut state);
        }
        if let Err(e) = result
            && !state.failed
        {
            state.failed = true;
            tracing::error!(
                path = %self.path.display(),
                "cannot record installed routes: {e}; routes may be left behind at the next \
                 start, where they block installation until removed by hand"
            );
        }
    }

    fn compact(&self, state: &mut State) -> io::Result<()> {
        let held = replay(&fs::read_to_string(&self.path)?, &self.header);
        state.file = rewrite(&self.path, &self.header, held.iter())?;
        state.lines = held.len();
        state.held = held.len();
        Ok(())
    }
}

impl RouteLedger for FibJournal {
    fn adding(&self, route: &OwnedRoute) {
        self.append('+', route);
    }

    fn removed(&self, route: &OwnedRoute) {
        self.append('-', route);
    }
}

/// Writes a new journal holding `routes`, atomically, and opens it for
/// appending.
fn rewrite<'a>(
    path: &Path,
    header: &str,
    routes: impl Iterator<Item = &'a OwnedRoute>,
) -> io::Result<File> {
    let mut text = format!("{header}\n");
    for route in routes {
        // Writing to a String does not fail.
        let _ = writeln!(text, "+ {}", encode(route));
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&temporary)?.write_all(text.as_bytes())?;
    fs::rename(&temporary, path)?;
    OpenOptions::new().append(true).open(path)
}

/// The routes held at the end of `text`. A journal of another scope holds
/// none; a line cut short or unreadable is skipped.
fn replay(text: &str, header: &str) -> HashSet<OwnedRoute> {
    let mut lines = text.split_inclusive('\n');
    let mut held = HashSet::new();
    if lines.next().map(str::trim_end) != Some(header) {
        return held;
    }
    for line in lines {
        let Some(line) = line.strip_suffix('\n') else {
            continue;
        };
        match line.split_once(' ') {
            Some(("+", rest)) => held.extend(decode(rest)),
            Some(("-", rest)) => {
                if let Some(route) = decode(rest) {
                    held.remove(&route);
                }
            }
            _ => {}
        }
    }
    held
}

fn encode(route: &OwnedRoute) -> String {
    let OwnedRoute {
        destination,
        prefix_len,
        table,
        metric,
        forwarding,
    } = route;
    let to = match forwarding {
        Forwarding::Blackhole => "blackhole".to_owned(),
        Forwarding::Via(next_hop) => format!(
            "via {} {} {}",
            next_hop.gateway,
            next_hop.interface.map_or(0, InterfaceIndex::get),
            u8::from(next_hop.onlink),
        ),
    };
    format!("{table} {metric} {destination} {prefix_len} {to}")
}

fn decode(line: &str) -> Option<OwnedRoute> {
    let mut words = line.split(' ');
    let table = words.next()?.parse().ok()?;
    let metric = words.next()?.parse().ok()?;
    let destination: IpAddr = words.next()?.parse().ok()?;
    let prefix_len = words.next()?.parse().ok()?;
    let forwarding = match words.next()? {
        "blackhole" => Forwarding::Blackhole,
        "via" => Forwarding::Via(ImmediateNextHop {
            gateway: words.next()?.parse().ok()?,
            interface: InterfaceIndex::new(words.next()?.parse().ok()?),
            onlink: match words.next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            },
        }),
        _ => return None,
    };
    words.next().is_none().then_some(OwnedRoute {
        destination,
        prefix_len,
        table,
        metric,
        forwarding,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(destination: &str, forwarding: Forwarding) -> OwnedRoute {
        OwnedRoute {
            destination: destination.parse().unwrap(),
            prefix_len: 24,
            table: 100,
            metric: 20,
            forwarding,
        }
    }

    fn via(gateway: &str, interface: u32, onlink: bool) -> Forwarding {
        Forwarding::Via(ImmediateNextHop {
            gateway: gateway.parse().unwrap(),
            interface: InterfaceIndex::new(interface),
            onlink,
        })
    }

    /// A temporary directory removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("pathvectord-journal-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn journal(&self) -> PathBuf {
            self.0.join("fib-journal")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sorted(mut routes: Vec<OwnedRoute>) -> Vec<OwnedRoute> {
        routes.sort_by_key(|r| (r.destination, r.metric));
        routes
    }

    #[test]
    fn the_next_start_is_given_what_was_held_and_not_given_up() {
        let dir = Dir::new("replay");
        let (journal, left) = FibJournal::open(&dir.journal(), "boot ns").unwrap();
        assert!(left.is_empty());
        let unicast = route("192.0.2.0", via("10.0.0.1", 3, true));
        let null = route("198.51.100.0", Forwarding::Blackhole);
        let withdrawn = route("203.0.113.0", via("fd00::1", 0, false));
        journal.adding(&unicast);
        journal.adding(&null);
        journal.adding(&withdrawn);
        journal.removed(&withdrawn);
        drop(journal);

        let (_, left) = FibJournal::open(&dir.journal(), "boot ns").unwrap();
        assert_eq!(sorted(left), [unicast, null]);
        // Nothing was given up since, so a further start is told again.
        let (_, left) = FibJournal::open(&dir.journal(), "boot ns").unwrap();
        assert_eq!(left.len(), 2);
    }

    #[test]
    fn a_journal_of_another_boot_or_namespace_is_discarded() {
        let dir = Dir::new("scope");
        let (journal, _) = FibJournal::open(&dir.journal(), "boot ns").unwrap();
        journal.adding(&route("192.0.2.0", Forwarding::Blackhole));
        drop(journal);
        let (_, left) = FibJournal::open(&dir.journal(), "other ns").unwrap();
        assert!(left.is_empty());
    }

    #[test]
    fn a_line_cut_short_by_a_dying_process_is_skipped() {
        let header = format!("{HEADER} s");
        let kept = route("192.0.2.0", Forwarding::Blackhole);
        let text = format!("{header}\n+ {}\n+ 100 20 198.51.1", encode(&kept));
        assert_eq!(replay(&text, &header), HashSet::from([kept]));
    }

    #[test]
    fn the_file_is_rewritten_once_it_has_outgrown_what_it_holds() {
        let dir = Dir::new("compact");
        let (journal, _) = FibJournal::open(&dir.journal(), "s").unwrap();
        let held = route("192.0.2.0", Forwarding::Blackhole);
        let churned = route("198.51.100.0", via("10.0.0.1", 3, false));
        journal.adding(&held);
        for _ in 0..COMPACT_AFTER {
            journal.adding(&churned);
            journal.removed(&churned);
        }
        let lines = fs::read_to_string(dir.journal()).unwrap().lines().count();
        assert!(lines <= COMPACT_AFTER + 2, "{lines}");
        drop(journal);
        let (_, left) = FibJournal::open(&dir.journal(), "s").unwrap();
        assert_eq!(left, [held]);
    }
}
