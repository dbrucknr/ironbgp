#![no_main]
#![forbid(unsafe_code)]

// The kernel route journal as a start finds it (issue #61): any bytes at the
// journal's path, opened by the daemon's own `FibJournal::open`
// (crates/ironbgpd/src/fib/journal.rs, compiled here by path because ironbgpd
// is a binary crate). What a start does with it:
//
// - "If it cannot be read or written, or `path` holds something else, which
//   is then left as it is": an error leaves the bytes untouched.
// - "One line per change: `+` a route about to be held, `~` one about to be
//   removed, `-` one no longer held." The routes returned are those held at
//   the end, by a model in this file.
// - "A last line without its newline was being written when the process
//   stopped: the change it names was never made, so it is skipped. A journal
//   of another scope holds nothing."
// - A complete line that cannot be read is `InvalidData`: damage is refused,
//   never half-trusted. A line naming a prefix longer than its family allows
//   is such a line: no kernel holds that route, and no start wrote it.
// - The start rewrites the file to hold what it returned, so the next start
//   returns the same routes.

#[allow(dead_code, unused_imports, clippy::all)]
#[path = "../../../crates/ironbgpd/src/fib/journal.rs"]
mod journal;

use std::{
    collections::HashSet,
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use ironbgp_sys::{
    Forwarding, OwnedRoute,
    fib::{ImmediateNextHop, InterfaceIndex},
};
use libfuzzer_sys::fuzz_target;

const MAGIC: &str = "ironbgp-fib-journal 1";
const SCOPE: &str = "boot-0 net:[4026531840]";

fn dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let d = base.join(format!("ironbgp-fuzz-journal-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    })
}

/// One route as a line names it: `table metric destination length` then
/// `blackhole` or `via gateway interface onlink`, single spaces.
fn route(text: &str) -> Option<OwnedRoute> {
    let w: Vec<&str> = text.split(' ').collect();
    let (table, metric, destination, prefix_len) = (
        w.first()?.parse().ok()?,
        w.get(1)?.parse().ok()?,
        w.get(2)?.parse::<IpAddr>().ok()?,
        w.get(3)?.parse::<u8>().ok()?,
    );
    // A length the family does not allow names no route: damage.
    let longest = if destination.is_ipv4() { 32 } else { 128 };
    if prefix_len > longest {
        return None;
    }
    let forwarding = match (w.get(4).copied()?, w.len()) {
        ("blackhole", 5) => Forwarding::Blackhole,
        ("via", 8) => Forwarding::Via(ImmediateNextHop {
            gateway: w[5].parse().ok()?,
            interface: InterfaceIndex::new(w[6].parse().ok()?),
            onlink: match w[7] {
                "0" => false,
                "1" => true,
                _ => return None,
            },
        }),
        _ => return None,
    };
    Some(OwnedRoute {
        destination,
        prefix_len,
        table,
        metric,
        forwarding,
    })
}

/// Ok(routes held) or Err(()) for a journal that must be refused.
fn model(bytes: &[u8], header: &str) -> Result<HashSet<OwnedRoute>, ()> {
    let mut held = HashSet::new();
    if bytes.is_empty() {
        return Ok(held);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or_default().trim_end();
    // The name and the version, each a whole word (`ironbgp-fib-journal 10` is
    // another version's, ADR-116).
    let mut words = first.split(' ');
    if words.next() != Some("ironbgp-fib-journal")
        || words.next().and_then(|v| v.parse::<u64>().ok()) != Some(1)
    {
        return Err(());
    }
    if first != header {
        return Ok(held);
    }
    for line in lines {
        let Some(line) = line.strip_suffix('\n') else {
            break;
        };
        let (sign, rest) = line.split_once(' ').ok_or(())?;
        let r = route(rest).ok_or(())?;
        match sign {
            "+" => {
                held.insert(r);
            }
            "~" => {}
            "-" => {
                held.remove(&r);
            }
            _ => return Err(()),
        }
    }
    Ok(held)
}

fn open(path: &Path) -> io::Result<HashSet<OwnedRoute>> {
    journal::FibJournal::open(path, SCOPE).map(|(_, left)| {
        let n = left.len();
        let set: HashSet<_> = left.into_iter().collect();
        assert_eq!(set.len(), n, "a route returned twice");
        set
    })
}

fuzz_target!(|data: &[u8]| {
    let Some((&choice, rest)) = data.split_first() else {
        return;
    };
    // Usually begin with this start's header, so the lines are reached.
    let header = format!("{MAGIC} {SCOPE}");
    let mut bytes = Vec::new();
    if choice & 1 == 1 {
        bytes.extend_from_slice(header.as_bytes());
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(rest);

    let path = dir().join("journal");
    let _ = fs::remove_file(&path);
    fs::write(&path, &bytes).unwrap();

    let want = model(&bytes, &header);
    let got = open(&path);
    match (&want, &got) {
        (Err(()), Err(e)) => {
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "refused for {e}");
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "a refused journal was changed"
            );
            return;
        }
        (Ok(held), Ok(left)) => assert_eq!(held, left, "routes left behind"),
        _ => panic!(
            "model {want:?}, start {got:?}, journal {:?}",
            String::from_utf8_lossy(&bytes)
        ),
    }

    // The rewritten journal holds exactly those routes, once each.
    let text = fs::read_to_string(&path).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some(header.as_str()), "rewritten header");
    let mut again = HashSet::new();
    for line in lines {
        let r = line.strip_prefix("+ ").and_then(route);
        assert!(r.is_some(), "rewritten line {line:?}");
        assert!(again.insert(r.unwrap()), "rewritten twice: {line:?}");
    }
    assert_eq!(Ok(&again), want.as_ref(), "the rewritten journal");
    let reopened = open(&path).expect("the rewritten journal reopens");
    assert_eq!(Ok(&reopened), want.as_ref(), "the next start");
});
