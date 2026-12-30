//! What validation found.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
};

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Severity {
    /// The daemon runs, but not as the file seems to say, or in a way an RFC
    /// discourages without forbidding.
    Warning,
    /// The daemon must not start, or the peer must not be added.
    Error,
}

/// What a finding is about, as the operator wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Subject {
    /// A key of `[daemon]`.
    Daemon(&'static str),
    /// A key of the `[[peers]]` entry for `address`.
    Peer {
        address: IpAddr,
        field: &'static str,
    },
    /// A key of the `[[bmp_station]]` entry for `address`.
    BmpStation {
        address: SocketAddr,
        field: &'static str,
    },
    /// A file or the combination of several settings that no one key owns.
    Other(String),
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daemon(field) => write!(f, "[daemon] {field}"),
            Self::Peer { address, field } => write!(f, "[[peers]] {address} {field}"),
            Self::BmpStation { address, field } => {
                write!(f, "[[bmp_station]] {address} {field}")
            }
            Self::Other(what) => f.write_str(what),
        }
    }
}

/// One thing wrong, or worth knowing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Issue {
    pub(crate) severity: Severity,
    pub(crate) subject: Subject,
    pub(crate) message: String,
    /// Set when the peer came from the sidecar rather than the config file,
    /// so the operator knows which file to fix.
    pub(crate) origin: Option<String>,
}

impl Issue {
    pub(crate) fn error(subject: Subject, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, subject, message)
    }

    pub(crate) fn warning(subject: Subject, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, subject, message)
    }

    fn new(severity: Severity, subject: Subject, message: impl Into<String>) -> Self {
        Self {
            severity,
            subject,
            message: message.into(),
            origin: None,
        }
    }

    /// The finding as the caller of a management request reads it: a request
    /// is about one peer, so only the setting is named.
    fn for_request(&self) -> String {
        match &self.subject {
            Subject::Peer { field, .. } => format!("{field}: {}", self.message),
            other => format!("{other}: {}", self.message),
        }
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.subject, self.message)?;
        if let Some(origin) = &self.origin {
            write!(f, " (from {origin})")?;
        }
        Ok(())
    }
}

/// Every finding of a validation, in the order the rules ran.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    issues: Vec<Issue>,
}

impl Report {
    pub(crate) fn push(&mut self, issue: Issue) {
        self.issues.push(issue);
    }

    pub(crate) fn error(&mut self, subject: Subject, message: impl Into<String>) {
        self.push(Issue::error(subject, message));
    }

    pub(crate) fn warning(&mut self, subject: Subject, message: impl Into<String>) {
        self.push(Issue::warning(subject, message));
    }

    /// Adds everything `other` found.
    pub(crate) fn extend(&mut self, other: Report) {
        self.issues.extend(other.issues);
    }

    /// Records, on every finding about one of the peers `from_sidecar` names,
    /// that the peer is not in the config file.
    pub(crate) fn mark_origin(&mut self, from_sidecar: impl Fn(IpAddr) -> bool, origin: &str) {
        for issue in &mut self.issues {
            if let Subject::Peer { address, .. } = issue.subject
                && from_sidecar(address)
            {
                issue.origin = Some(origin.to_owned());
            }
        }
    }

    fn of(&self, severity: Severity) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(move |i| i.severity == severity)
    }

    /// What stops the daemon from starting.
    pub(crate) fn errors(&self) -> impl Iterator<Item = &Issue> {
        self.of(Severity::Error)
    }

    /// What does not stop it but is worth saying.
    pub(crate) fn warnings(&self) -> impl Iterator<Item = &Issue> {
        self.of(Severity::Warning)
    }

    /// Whether the configuration may be started.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.errors().next().is_none()
    }

    /// The number of errors.
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.errors().count()
    }

    /// The number of warnings.
    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.warnings().count()
    }

    /// The errors as one message for the caller of a management request, or
    /// `None` if there are none. Names each key as the request calls it.
    pub(crate) fn refusal(&self) -> Option<String> {
        let lines: Vec<String> = self.errors().map(Issue::for_request).collect();
        (!lines.is_empty()).then(|| lines.join("; "))
    }

    /// The warnings for the caller of a management request that was carried
    /// out, each naming its key as the request calls it.
    pub(crate) fn request_warnings(&self) -> Vec<String> {
        self.warnings().map(Issue::for_request).collect()
    }

    /// Every finding, errors first.
    pub(crate) fn issues(&self) -> impl Iterator<Item = &Issue> {
        self.errors().chain(self.warnings())
    }
}

impl fmt::Display for Report {
    /// One line per finding, errors first, each starting with its severity.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, issue) in self.issues().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            let label = match issue.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            write!(f, "{label}: {issue}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl Report {
    /// The messages of the errors, each prefixed by what it is about.
    pub(crate) fn error_lines(&self) -> Vec<String> {
        self.errors().map(ToString::to_string).collect()
    }

    pub(crate) fn warning_lines(&self) -> Vec<String> {
        self.warnings().map(ToString::to_string).collect()
    }
}
