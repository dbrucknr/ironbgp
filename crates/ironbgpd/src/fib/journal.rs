//! The record of which kernel routes are this daemon's, kept across restarts.
//!
//! `RTPROT_BGP` says a BGP speaker added a route, not which one. So that a
//! restarted daemon can remove what it left behind, and nothing else, every
//! change is written here, and synced, before the kernel is asked for it (a
//! [`RouteLedger`]). At the next start exactly the recorded routes are removed
//! (issue #61).
//!
//! The record only has to outlive the process: the routes themselves do not
//! survive a reboot or their network namespace, and a record made in another
//! boot or namespace is discarded. A tmpfs is enough.
//!
//! One line per change: `+` a route about to be held, `~` one about to be
//! removed, `-` one no longer held. The file is rewritten when it has grown
//! well past what it holds. A journal in another format version is refused and
//! left as it is (ADR-116).
//!
//! # When it cannot be written
//!
//! A failed write or sync, or the file being removed or replaced, fails the
//! journal: [`record`](RouteLedger::record) refuses everything, so the kernel
//! is not changed, until [`recover`](RouteLedger::recover) has written a whole
//! new file. A route whose removal could not be noted stays recorded until
//! then.

use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use ironbgp_sys::{
    Forwarding, OwnedRoute, RouteLedger,
    fib::{ImmediateNextHop, InterfaceIndex},
};

/// What every journal of this format begins with, before the scope.
const MAGIC: &str = "ironbgp-fib-journal 1";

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
    /// Why nothing can be recorded.
    failure: Option<String>,
    /// Changes already synced by the latest batch, not to be written again.
    adding: HashSet<OwnedRoute>,
    removing: HashSet<OwnedRoute>,
    /// Routes given up while that could not be noted.
    given_up: HashSet<OwnedRoute>,
}

impl FibJournal {
    /// Opens the journal at `path` for `scope`, proves it can be written, and
    /// returns it with the routes a previous run recorded and did not give up.
    ///
    /// # Errors
    ///
    /// If it cannot be read or written, or `path` holds something else, which
    /// is then left as it is.
    pub(crate) fn open(path: &Path, scope: &str) -> io::Result<(Self, Vec<OwnedRoute>)> {
        let header = format!("{MAGIC} {scope}");
        let left_behind: Vec<OwnedRoute> = read(path, &header)?.into_iter().collect();
        let file = rewrite(path, &header, left_behind.iter())?;
        let journal = Self {
            path: path.to_owned(),
            header,
            state: Mutex::new(State {
                file,
                lines: left_behind.len(),
                held: left_behind.len(),
                failure: None,
                adding: HashSet::new(),
                removing: HashSet::new(),
                given_up: HashSet::new(),
            }),
        };
        Ok((journal, left_behind))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the lines for whatever of `adding` and `removing` the latest
    /// batch has not, and syncs them.
    fn commit(
        &self,
        state: &mut State,
        adding: &[OwnedRoute],
        removing: &[OwnedRoute],
    ) -> io::Result<()> {
        if let Some(why) = &state.failure {
            return Err(io::Error::other(why.clone()));
        }
        // Appending to a file that no longer has the name would record nothing.
        if !same_file(&self.path, &state.file) {
            let why = "the journal was removed or replaced".to_owned();
            state.failure = Some(why.clone());
            return Err(io::Error::other(why));
        }
        let mut text = String::new();
        let (mut lines, mut held) = (0, 0);
        for route in adding.iter().filter(|r| !state.adding.contains(r)) {
            // Writing to a String does not fail.
            let _ = writeln!(text, "+ {}", encode(route));
            lines += 1;
            held += 1;
        }
        for route in removing.iter().filter(|r| !state.removing.contains(r)) {
            let _ = writeln!(text, "~ {}", encode(route));
            lines += 1;
        }
        if text.is_empty() {
            return Ok(());
        }
        let result = state
            .file
            .write_all(text.as_bytes())
            .and_then(|()| state.file.sync_data());
        if let Err(e) = result {
            state.failure = Some(e.to_string());
            return Err(e);
        }
        state.lines += lines;
        state.held += held;
        Ok(())
    }

    fn compact(&self, state: &mut State) -> io::Result<()> {
        let held = read(&self.path, &self.header)?;
        state.file = rewrite(&self.path, &self.header, held.iter())?;
        state.lines = held.len();
        state.held = held.len();
        Ok(())
    }
}

impl RouteLedger for FibJournal {
    fn record(&self, adding: &[OwnedRoute], removing: &[OwnedRoute]) -> io::Result<()> {
        let mut state = self.state();
        self.commit(&mut state, adding, removing)
    }

    fn prepare(&self, adding: &[OwnedRoute], removing: &[OwnedRoute]) -> io::Result<()> {
        let mut state = self.state();
        state.adding.clear();
        state.removing.clear();
        self.commit(&mut state, adding, removing)?;
        state.adding.extend(adding);
        state.removing.extend(removing);
        if state.lines > COMPACT_AFTER
            && state.lines / 4 > state.held
            && let Err(e) = self.compact(&mut state)
        {
            state.failure = Some(e.to_string());
            return Err(e);
        }
        Ok(())
    }

    /// Not synced: if it is lost the route stays recorded, and the next start
    /// finds nothing to remove.
    fn removed(&self, route: &OwnedRoute) {
        let mut state = self.state();
        state.adding.remove(route);
        state.removing.remove(route);
        let line = format!(
            "- {}
",
            encode(route)
        );
        if state.failure.is_none() {
            match state.file.write_all(line.as_bytes()) {
                Ok(()) => {
                    state.lines += 1;
                    state.held = state.held.saturating_sub(1);
                    return;
                }
                Err(e) => state.failure = Some(e.to_string()),
            }
        }
        state.given_up.insert(*route);
    }

    fn failure(&self) -> Option<String> {
        let mut state = self.state();
        if state.failure.is_none() && !same_file(&self.path, &state.file) {
            state.failure = Some("the journal was removed or replaced".to_owned());
        }
        state
            .failure
            .as_ref()
            .map(|why| format!("{}: {why}", self.path.display()))
    }

    /// Writes a whole new journal of what is held, what the old one still
    /// records, and nothing given up since it failed.
    fn recover(&self, held: &[OwnedRoute]) -> io::Result<()> {
        let mut state = self.state();
        let mut records = match read(&self.path, &self.header) {
            Ok(records) => records,
            // A write cut short by the failure; what is held is known anyway.
            Err(e) if e.kind() == io::ErrorKind::InvalidData && is_ours(&self.path) => {
                HashSet::new()
            }
            Err(e) => return Err(e),
        };
        records.retain(|route| !state.given_up.contains(route));
        records.extend(held);
        state.file = rewrite(&self.path, &self.header, records.iter())?;
        state.lines = records.len();
        state.held = records.len();
        state.adding.clear();
        state.removing.clear();
        state.given_up.clear();
        state.failure = None;
        Ok(())
    }
}

/// Whether `path` still names `file`.
fn same_file(path: &Path, file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(path), file.metadata()) {
            (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        path.exists()
    }
}

/// Whether `path` holds a journal of this format, whatever follows its header.
fn is_ours(path: &Path) -> bool {
    fs::read(path).is_ok_and(|bytes| {
        let header = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
        check_format(&String::from_utf8_lossy(header)).is_ok()
    })
}

/// Whether a start could use the journal at `path`, for `ironbgpd check`.
/// Changes nothing.
///
/// # Errors
///
/// As [`FibJournal::open`] fails on what the file holds.
pub(crate) fn check(path: &Path, scope: &str) -> io::Result<()> {
    read(path, &format!("{MAGIC} {scope}")).map(|_| ())
}

/// Refuses a first line that is not this format's. The version is compared
/// whole: version 10 also begins with [`MAGIC`], and taken for a journal of
/// another scope it would be replaced, and its routes forgotten.
fn check_format(first: &str) -> io::Result<()> {
    let version_of = |line: &str| {
        let mut words = line.split(' ');
        (words.next() == MAGIC.split(' ').next())
            .then(|| words.next()?.parse::<u64>().ok())
            .flatten()
    };
    let why = match (version_of(first), version_of(MAGIC)) {
        (Some(found), Some(ours)) if found == ours => return Ok(()),
        (Some(found), Some(ours)) => {
            format!("it is in format version {found}, and this ironbgpd reads version {ours}")
        }
        _ => "the file is not a route journal".to_owned(),
    };
    Err(io::Error::new(io::ErrorKind::InvalidData, why))
}

/// The routes recorded at `path`; none if there is no file yet.
fn read(path: &Path, header: &str) -> io::Result<HashSet<OwnedRoute>> {
    match fs::read_to_string(path) {
        Ok(text) => replay(&text, header),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(e) => Err(e),
    }
}

/// Where [`rewrite`] writes the new journal before renaming it over `path`.
/// One left by an interrupted rewrite is opened for writing and truncated.
pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    PathBuf::from(temporary)
}

/// Writes a new journal holding `routes`, atomically and synced, and opens it
/// for appending.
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
    let temporary = temporary_path(path);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    // So that the new name is as durable as the contents.
    if let Some(directory) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        File::open(directory)?.sync_all()?;
    }
    OpenOptions::new().append(true).open(path)
}

/// The routes held at the end of `text`.
///
/// A last line without its newline was being written when the process stopped:
/// the change it names was never made, so it is skipped. A journal of another
/// scope holds nothing.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidData`] if `text` is not a journal of this format's
/// version, or a complete line cannot be read.
fn replay(text: &str, header: &str) -> io::Result<HashSet<OwnedRoute>> {
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let mut held = HashSet::new();
    if text.is_empty() {
        return Ok(held);
    }
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or_default().trim_end();
    check_format(first)?;
    if first != header {
        return Ok(held);
    }
    for (number, line) in lines.enumerate() {
        let Some(line) = line.strip_suffix('\n') else {
            break;
        };
        let unreadable = || invalid(format!("line {} of the journal is damaged", number + 2));
        let (sign, rest) = line.split_once(' ').ok_or_else(unreadable)?;
        let route = decode(rest).ok_or_else(unreadable)?;
        match sign {
            "+" => {
                held.insert(route);
            }
            // About to be removed: still held until `-` says otherwise.
            "~" => {}
            "-" => {
                held.remove(&route);
            }
            _ => return Err(unreadable()),
        }
    }
    Ok(held)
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
    let prefix_len: u8 = words.next()?.parse().ok()?;
    // Only a route the kernel held was written, so a length its family does
    // not allow is damage, not a route to remove: removing it would fail at
    // every start, and it would stay owed for good.
    let longest = if destination.is_ipv4() { 32 } else { 128 };
    if prefix_len > longest {
        return None;
    }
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

    fn sorted(mut routes: Vec<OwnedRoute>) -> Vec<OwnedRoute> {
        routes.sort_by_key(|r| (r.destination, r.metric));
        routes
    }

    fn open(path: &Path) -> (FibJournal, Vec<OwnedRoute>) {
        FibJournal::open(path, "boot ns").unwrap()
    }

    /// Makes every further write to the file fail, as a full or broken disk
    /// would.
    fn break_writes(journal: &FibJournal) {
        let mut state = journal.state();
        // The same file, so only the writing fails.
        state.file = File::open(&journal.path).unwrap();
    }

    fn null(destination: &str) -> OwnedRoute {
        route(destination, Forwarding::Blackhole)
    }

    #[test]
    fn the_next_start_is_given_what_was_held_and_not_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, left) = open(&path);
        assert!(left.is_empty());
        let unicast = route("192.0.2.0", via("10.0.0.1", 3, true));
        let blackhole = null("198.51.100.0");
        let withdrawn = route("203.0.113.0", via("fd00::1", 0, false));
        journal
            .record(&[unicast, blackhole, withdrawn], &[])
            .unwrap();
        journal.record(&[], &[withdrawn]).unwrap();
        journal.removed(&withdrawn);
        drop(journal);

        let (_, left) = open(&path);
        assert_eq!(sorted(left), [unicast, blackhole]);
        // Nothing was given up since, so a further start is told again.
        assert_eq!(open(&path).1.len(), 2);
    }

    /// Crash points between the record and the kernel: after `+` the route may
    /// be there; after `~` it may still be; either way it is reported.
    #[test]
    fn a_stop_after_any_line_still_names_what_the_kernel_may_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let a = null("192.0.2.0");

        let (journal, _) = open(&path);
        journal.record(&[a], &[]).unwrap();
        drop(journal); // before the kernel was asked, or just after
        assert_eq!(open(&path).1, [a]);

        let (journal, _) = open(&path);
        journal.record(&[], &[a]).unwrap();
        drop(journal); // before the removal, or just after
        assert_eq!(open(&path).1, [a]);

        let (journal, _) = open(&path);
        journal.removed(&a);
        drop(journal);
        assert!(open(&path).1.is_empty());
    }

    #[test]
    fn a_batch_costs_no_further_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        let (a, b) = (null("192.0.2.0"), null("198.51.100.0"));
        journal.prepare(&[a, b], &[]).unwrap();
        let after_batch = fs::read_to_string(&path).unwrap();
        journal.record(&[a], &[]).unwrap();
        journal.record(&[b], &[]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), after_batch);
        // Given up, so adding it again has to be written again.
        journal.removed(&a);
        journal.record(&[a], &[]).unwrap();
        assert_eq!(open(&path).1.len(), 2);
    }

    #[test]
    fn journal_of_another_boot_or_namespace_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        journal.record(&[null("192.0.2.0")], &[]).unwrap();
        drop(journal);
        let (_, left) = FibJournal::open(&path, "other ns").unwrap();
        assert!(left.is_empty());
    }

    /// The header is the on-disk format: the format name and version, then the
    /// scope the routes belong to.
    #[test]
    fn the_file_begins_with_the_format_header_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        journal.record(&[null("192.0.2.0")], &[]).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next(), Some("ironbgp-fib-journal 1 boot ns"));
    }

    /// `tests/formats/fib-journal-v1`, a journal an ironbgpd wrote (ADR-116),
    /// and what it records.
    const COMMITTED: &str = include_str!("../../tests/formats/fib-journal-v1");
    const COMMITTED_SCOPE: &str = "00000000-0000-4000-8000-000000000000 net:[4026531840]";

    fn committed_routes() -> [OwnedRoute; 3] {
        [
            route("192.0.2.0", via("10.0.0.1", 3, true)),
            OwnedRoute {
                destination: "2001:db8::".parse().unwrap(),
                prefix_len: 48,
                table: 254,
                metric: 1024,
                forwarding: via("fe80::1", 0, false),
            },
            null("198.51.100.0"),
        ]
    }

    /// The committed journal names the same routes as ever, and the same
    /// changes are still written as the same bytes, so that the version that
    /// wrote it could read them back after a rollback.
    #[test]
    fn the_committed_journal_reads_and_writes_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let [unicast, unicast_v6, blackhole] = committed_routes();
        let withdrawn = null("203.0.113.0");

        fs::write(&path, COMMITTED).unwrap();
        check(&path, COMMITTED_SCOPE).unwrap();
        let (_, left) = FibJournal::open(&path, COMMITTED_SCOPE).unwrap();
        assert_eq!(
            left.into_iter().collect::<HashSet<_>>(),
            HashSet::from([unicast, unicast_v6, blackhole])
        );

        fs::remove_file(&path).unwrap();
        let (journal, _) = FibJournal::open(&path, COMMITTED_SCOPE).unwrap();
        journal
            .record(&[unicast, unicast_v6, blackhole, withdrawn], &[])
            .unwrap();
        journal.record(&[], &[withdrawn]).unwrap();
        journal.removed(&withdrawn);
        assert_eq!(fs::read_to_string(&path).unwrap(), COMMITTED);
    }

    /// Another version's journal names routes that are still in the kernel. It
    /// is refused and left as it is, by `check` and by a start: taken for a
    /// journal of another boot, which holds nothing, it would be replaced and
    /// those routes forgotten. Version 10 also begins with version 1's text.
    #[test]
    fn a_journal_of_another_version_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        for version in ["2", "10", "0"] {
            let text = COMMITTED.replacen("journal 1", &format!("journal {version}"), 1);
            fs::write(&path, &text).unwrap();
            for error in [
                check(&path, COMMITTED_SCOPE).unwrap_err(),
                FibJournal::open(&path, COMMITTED_SCOPE)
                    .map(|_| ())
                    .unwrap_err(),
            ] {
                assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{version}");
                assert!(
                    error
                        .to_string()
                        .contains(&format!("version {version}, and")),
                    "{error}"
                );
            }
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "{version}");
        }
    }

    /// The same while running: a journal of another version put in this one's
    /// place is not overwritten by the recovery.
    #[test]
    fn recovery_does_not_replace_a_journal_of_another_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        let other = COMMITTED.replacen("journal 1", "journal 10", 1);
        fs::remove_file(&path).unwrap();
        fs::write(&path, &other).unwrap();
        assert!(journal.failure().is_some());
        assert!(journal.recover(&[null("192.0.2.0")]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), other);
    }

    #[test]
    fn unwritable_storage_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // No such directory, and a directory where the file should be.
        for path in [dir.path().join("missing/journal"), dir.path().to_owned()] {
            assert!(FibJournal::open(&path, "s").is_err(), "{}", path.display());
        }
    }

    /// Pointing `fib_journal` at another file must not destroy it.
    #[test]
    fn another_file_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ironbgpd.toml");
        fs::write(&path, "[daemon]\n").unwrap();
        let error = FibJournal::open(&path, "s").map(|_| ()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[daemon]\n");
    }

    #[test]
    fn a_line_cut_short_is_skipped_but_a_damaged_one_is_refused() {
        let header = format!("{MAGIC} s");
        let kept = null("192.0.2.0");
        let cut = format!("{header}\n+ {}\n+ 100 20 198.51.1", encode(&kept));
        assert_eq!(replay(&cut, &header).unwrap(), HashSet::from([kept]));
        let damaged = format!("{header}\n+ 100 20 198.51.1\n+ {}\n", encode(&kept));
        assert_eq!(
            replay(&damaged, &header).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// A line naming a prefix longer than its family allows names no route a
    /// kernel held, so no start wrote it: damage, refused like any other, and
    /// the file left as it is. Found by the `fib_journal` fuzz target.
    #[test]
    fn a_prefix_longer_than_its_family_allows_is_damage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let header = format!("{MAGIC} boot ns");
        for line in [
            "+ 100 20 192.0.2.0 33 blackhole",
            "+ 100 20 2001:db8:: 129 via fe80::1 3 1",
            "- 100 20 192.0.2.0 255 blackhole",
        ] {
            let text = format!("{header}\n+ 100 20 198.51.100.0 24 blackhole\n{line}\n");
            fs::write(&path, &text).unwrap();
            let error = FibJournal::open(&path, "boot ns").map(|_| ()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{line}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "{line}");
        }
        // The longest each family allows is still a route.
        let text = format!(
            "{header}\n+ 100 20 192.0.2.1 32 blackhole\n+ 100 20 2001:db8::1 128 blackhole\n"
        );
        fs::write(&path, &text).unwrap();
        assert_eq!(open(&path).1.len(), 2);
    }

    #[test]
    fn a_failed_write_refuses_everything_until_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        let (a, b, c) = (null("192.0.2.0"), null("198.51.100.0"), null("203.0.113.0"));
        journal.record(&[a, b], &[]).unwrap();
        break_writes(&journal);

        assert!(journal.record(&[c], &[]).is_err());
        assert!(journal.prepare(&[], &[a]).is_err());
        assert!(journal.failure().is_some());
        // Removed from the kernel while the journal could not say so.
        journal.removed(&a);

        journal.recover(&[b]).unwrap();
        assert_eq!(journal.failure(), None);
        journal.record(&[c], &[]).unwrap();
        assert_eq!(sorted(open(&path).1), [b, c]);
    }

    #[test]
    fn a_journal_removed_underneath_fails_and_recovers_what_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        let a = null("192.0.2.0");
        journal.record(&[a], &[]).unwrap();
        fs::remove_file(&path).unwrap();

        assert!(journal.record(&[null("198.51.100.0")], &[]).is_err());
        assert!(journal.failure().unwrap().contains("removed or replaced"));
        journal.recover(&[a]).unwrap();
        assert_eq!(open(&path).1, [a]);
    }

    #[test]
    fn the_file_is_rewritten_once_it_has_outgrown_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (journal, _) = open(&path);
        let held = null("192.0.2.0");
        let churned = route("198.51.100.0", via("10.0.0.1", 3, false));
        journal.record(&[held], &[]).unwrap();
        for _ in 0..COMPACT_AFTER / 2 {
            journal.removed(&churned);
            journal.removed(&churned);
        }
        journal.prepare(&[held], &[]).unwrap();
        let lines = fs::read_to_string(&path).unwrap().lines().count();
        assert!(lines <= 3, "{lines}");
        assert_eq!(open(&path).1, [held]);
    }
}
