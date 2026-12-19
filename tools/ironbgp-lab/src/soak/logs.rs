//! ironbgpd's log: every line read, WARN and ERROR counted by type, and each
//! type looked up in the reviewed list.

use std::collections::BTreeMap;

use serde::Serialize;

/// The line ironbgpd writes when it had to drop some (ADR-094). No review
/// allows it.
pub const LINES_LOST: &str = "log lines were lost";
/// How a panic starts, from the standard hook or ironbgpd's own.
pub const PANIC: &str = "panicked at";

/// A log line's kind: level, target and message without its fields, spans and
/// numbers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Kind {
    pub level: String,
    pub target: String,
    pub message: String,
}

/// Reads `TIME LEVEL span{..}: target: message key=value ...`, the format of
/// ironbgpd without colours. None when the line is not one.
#[must_use]
pub fn kind(line: &str) -> Option<Kind> {
    let (time, rest) = line.split_once(' ')?;
    if !(time.ends_with('Z') && time.contains('T')) {
        return None;
    }
    let (level, mut rest) = rest.trim_start().split_once(' ')?;
    if !matches!(level, "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE") {
        return None;
    }
    // Spans: `name{fields}:`, perhaps several, then a space.
    while let Some(open) = rest.find('{') {
        if !rest[..open]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            break;
        }
        rest = rest[close(rest, open)?..].strip_prefix(':')?.trim_start();
    }
    let (target, message) = rest.split_once(": ")?;
    Some(Kind {
        level: level.to_owned(),
        target: target.to_owned(),
        message: without_fields(message),
    })
}

/// The index after the brace that closes the one at `open`, quotes respected.
fn close(s: &str, open: usize) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices().skip_while(|(i, _)| *i < open) {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '{' if !quoted => depth += 1,
            '}' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The message up to its first ` key=`, each run of digits as `N`.
fn without_fields(message: &str) -> String {
    let mut out = String::new();
    for word in message.split(' ') {
        let is_field = word.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.".contains(c))
        });
        if is_field {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let mut digits = false;
        for c in word.chars() {
            if !c.is_ascii_digit() {
                out.push(c);
            } else if !digits {
                out.push('N');
            }
            digits = c.is_ascii_digit();
        }
    }
    out
}

/// One reviewed type: what it is, how often a run may log it, and why that is
/// not a fault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reviewed {
    pub kind: Kind,
    pub most: u64,
    pub why: String,
}

/// Parses the reviewed list: tab-separated level, target, message, most per
/// run, reason. `#` starts a comment.
///
/// # Errors
///
/// On a line without all five, or one that allows lost lines.
pub fn reviewed(text: &str) -> Result<Vec<Reviewed>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|(n, l)| {
            let f: Vec<&str> = l.split('\t').collect();
            let [level, target, message, most, why] = f[..] else {
                return Err(format!("reviewed types, line {}: want 5 fields", n + 1));
            };
            if message.contains(LINES_LOST) || why.trim().is_empty() {
                return Err(format!("reviewed types, line {}: not reviewable", n + 1));
            }
            Ok(Reviewed {
                kind: Kind {
                    level: level.to_owned(),
                    target: target.to_owned(),
                    message: message.to_owned(),
                },
                most: most
                    .parse()
                    .map_err(|e| format!("reviewed types, line {}: {e}", n + 1))?,
                why: why.to_owned(),
            })
        })
        .collect()
}

/// What a log held.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Count {
    pub lines: u64,
    /// WARN and ERROR by type, with the first line of each.
    #[serde(serialize_with = "as_list")]
    pub types: BTreeMap<Kind, (u64, String)>,
    /// Lines that are not in the log's format, the first few.
    pub unreadable: Vec<String>,
    pub panics: Vec<String>,
}

/// JSON has only strings for keys.
fn as_list<S: serde::Serializer>(
    types: &BTreeMap<Kind, (u64, String)>,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_seq(types)
}

impl Count {
    pub fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.lines += 1;
        if line.contains(PANIC) && self.panics.len() < 10 {
            self.panics.push(line.to_owned());
        }
        match kind(line) {
            Some(k) if k.level == "WARN" || k.level == "ERROR" => {
                self.types.entry(k).or_insert((0, line.to_owned())).0 += 1;
            }
            None if self.unreadable.len() < 10 => self.unreadable.push(line.to_owned()),
            _ => {}
        }
    }

    /// Every type that is not reviewed, or was logged more often than its
    /// review allows.
    #[must_use]
    pub fn unexplained(&self, reviewed: &[Reviewed]) -> Vec<String> {
        self.types
            .iter()
            .filter_map(|(k, (n, first))| {
                let most = reviewed.iter().find(|r| r.kind == *k).map_or(0, |r| r.most);
                (*n > most).then(|| {
                    format!(
                        "{n} of {} {}: {:?} ({most} reviewed), first: {first}",
                        k.level, k.target, k.message
                    )
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(level: &str, target: &str, message: &str) -> Kind {
        Kind {
            level: level.into(),
            target: target.into(),
            message: message.into(),
        }
    }

    #[test]
    fn kinds_leave_out_spans_fields_and_numbers() {
        // The first two are from docs/src/deploy/logging.md.
        for (line, want) in [
            (
                "2026-12-18T20:00:00.000001Z  WARN session{peer=192.0.2.1 peer_as=64496}: ironbgpd::session: NOTIFICATION received peer=192.0.2.1 fsm_state=Established notification=Cease/Administrative Shutdown",
                k("WARN", "ironbgpd::session", "NOTIFICATION received"),
            ),
            (
                "2026-12-18T20:00:00.000001Z  WARN ironbgpd::log: log lines were lost: standard output was not read fast enough, or could not be written queue_full=3 write_failed=0",
                k(
                    "WARN",
                    "ironbgpd::log",
                    "log lines were lost: standard output was not read fast enough, or could not be written",
                ),
            ),
            (
                "2026-12-18T20:00:00.000001Z ERROR a{x=\"}\"}:b: ironbgpd::daemon: gave up after 120 s on 192.0.2.1:179",
                k(
                    "ERROR",
                    "b",
                    "ironbgpd::daemon: gave up after N s on N.N.N.N:N",
                ),
            ),
        ] {
            assert_eq!(kind(line), Some(want), "{line}");
        }
        assert_eq!(kind("thread 'main' panicked at src/main.rs:1:1:"), None);
        assert_eq!(kind(""), None);
    }

    #[test]
    fn a_type_passes_only_while_its_review_allows() {
        let list = reviewed("# why\nWARN\tironbgpd\tslow peer\t2\tthe router boots\n").unwrap();
        let mut c = Count::default();
        for _ in 0..2 {
            c.line("2026-12-18T20:00:00Z  WARN ironbgpd: slow peer peer=192.0.2.1");
        }
        assert!(c.unexplained(&list).is_empty());
        c.line("2026-12-18T20:00:00Z  WARN ironbgpd: slow peer peer=192.0.2.1");
        assert_eq!(c.unexplained(&list).len(), 1);
        c.line("2026-12-18T20:00:00Z ERROR ironbgpd: slow peer");
        assert_eq!(c.unexplained(&list).len(), 2);
        c.line("2026-12-18T20:00:00Z  INFO ironbgpd: anything");
        assert_eq!((c.lines, c.unexplained(&list).len()), (5, 2));
    }

    #[test]
    fn lost_lines_cannot_be_reviewed_and_a_review_needs_a_reason() {
        assert!(reviewed("WARN\tironbgpd::log\tlog lines were lost: x\t1\tfine\n").is_err());
        assert!(reviewed("WARN\tironbgpd\tslow peer\t1\t\n").is_err());
        assert!(reviewed("WARN ironbgpd slow\n").is_err());
    }

    #[test]
    fn a_panic_and_an_unreadable_line_are_kept() {
        let mut c = Count::default();
        c.line("thread 'tokio-runtime-worker' panicked at crates/x.rs:1:2:");
        assert_eq!((c.panics.len(), c.unreadable.len()), (1, 1));
    }
}
