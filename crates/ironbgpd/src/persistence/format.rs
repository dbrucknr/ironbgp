//! The dynamic-peer sidecar's text format. No I/O.
//!
//! Version 1 is TOML:
//!
//! ```toml
//! version = 1
//!
//! [[peers]]
//! address = "192.0.2.1"
//! port = 179
//! remote_as = 65001
//!
//! [[policy]]          # only when there are stored policy changes
//! address = "192.0.2.1"
//! direction = "export"
//! action = "reject"
//! base_ipv4 = "accept"
//! base_ipv6 = "accept"
//! ```
//!
//! The format written before it had no `version` key. It is still read, and
//! the next write produces version 1.
//!
//! Version 2 adds the peer key `advertisement_interval` (ADR-091). Version 3
//! adds `ebgp_multihop`, `ttl_security_hops`, `idle_hold_time`,
//! `max_idle_hold_time` and `automatic_retry_limit` (ADR-117). Version 4 adds
//! `send_rate_limit` (ADR-123). A file is
//! written in the oldest version that has every key its entries set, so a
//! rollback to a build that reads only that version is refused (as newer) only
//! when it would lose a setting.
//!
//! Reading is all or nothing: a file with anything in it that this build
//! cannot honour is refused, so a peer is never silently left out. No error
//! quotes the file, which holds passwords.
//!
//! **A new key in an entry needs a new version**: a build that did not know the
//! key would otherwise refuse the file as corrupt instead of as newer.

use std::{collections::HashSet, fmt, net::IpAddr};

use serde::Serialize;

use super::policy::StoredPolicy;
use crate::config::{PeerConfig, describe_toml_error};

/// The newest version [`encode`] writes, and [`decode`] reads.
const CURRENT_VERSION: i64 = 4;

/// Every key a version 1 (or unversioned) entry may hold.
const PEER_KEYS_V1: &[&str] = &[
    "address",
    "port",
    "remote_as",
    "import_default",
    "import_default_v6",
    "export_default",
    "md5_password",
    "is_rr_client",
    "next_hop_self",
    "originated_next_hop_v4",
    "originated_next_hop_v6",
    "hold_time",
    "shutdown_message",
    "connect_retry_time",
    "max_prefixes_v4",
    "max_prefixes_v6",
    "max_prefixes_restart",
    "role",
    "confederation_member",
    "stale_route_time",
    "blackhole_authorized_prefixes",
];

/// The keys version 2 adds to [`PEER_KEYS_V1`].
const PEER_KEYS_ADDED_V2: &[&str] = &["advertisement_interval"];

/// The keys version 3 adds. The config file had them before `AddPeer` could
/// set them, so no sidecar did.
const PEER_KEYS_ADDED_V3: &[&str] = &[
    "ebgp_multihop",
    "ttl_security_hops",
    "idle_hold_time",
    "max_idle_hold_time",
    "automatic_retry_limit",
];

/// The key version 4 adds.
const PEER_KEYS_ADDED_V4: &[&str] = &["send_rate_limit"];

/// The format a sidecar was read in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FormatVersion {
    /// Written before the format had a version.
    Unversioned,
    V1,
    V2,
    V3,
    V4,
}

impl FormatVersion {
    /// Whether an entry of this version may hold `key`.
    fn allows(self, key: &str) -> bool {
        PEER_KEYS_V1.contains(&key)
            || (self >= Self::V2 && PEER_KEYS_ADDED_V2.contains(&key))
            || (self >= Self::V3 && PEER_KEYS_ADDED_V3.contains(&key))
            || (self >= Self::V4 && PEER_KEYS_ADDED_V4.contains(&key))
    }

    /// The oldest version that can hold everything `peer` sets.
    fn needed_for(peer: &PeerConfig) -> Self {
        if peer.send_rate_limit.is_some() {
            Self::V4
        } else if peer.ebgp_multihop.is_some()
            || peer.ttl_security_hops.is_some()
            || peer.idle_hold_time.is_some()
            || peer.max_idle_hold_time.is_some()
            || peer.automatic_retry_limit.is_some()
        {
            Self::V3
        } else if peer.advertisement_interval.is_some() {
            Self::V2
        } else {
            Self::V1
        }
    }

    /// The `version` key of a file written in it.
    fn number(self) -> i64 {
        match self {
            // Never written: the next write of such a file is version 1 or later.
            Self::Unversioned | Self::V1 => 1,
            Self::V2 => 2,
            Self::V3 => 3,
            Self::V4 => CURRENT_VERSION,
        }
    }
}

impl fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unversioned => f.write_str("unversioned"),
            Self::V1 => f.write_str("version 1"),
            Self::V2 => f.write_str("version 2"),
            Self::V3 => f.write_str("version 3"),
            Self::V4 => f.write_str("version 4"),
        }
    }
}

/// A sidecar's contents.
pub(crate) struct Sidecar {
    pub(crate) version: FormatVersion,
    pub(crate) contents: Contents,
}

/// What a sidecar holds, whatever format it was read in.
#[derive(Default, Clone)]
pub(crate) struct Contents {
    /// The dynamic peers.
    pub(crate) peers: Vec<PeerConfig>,
    /// Policy changes, for dynamic peers and config-file peers alike.
    pub(crate) policies: Vec<StoredPolicy>,
}

/// Why a sidecar's text cannot be used. Holds descriptions that never quote it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FormatError {
    /// Not TOML.
    Syntax(String),
    /// Written by a newer ironbgpd.
    Newer { found: i64 },
    /// TOML, but not a sidecar this build can honour in full.
    Corrupt(String),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(why) => write!(f, "not valid TOML: {why}"),
            Self::Newer { found } => write!(
                f,
                "format version {found} is newer than this ironbgpd reads \
                 (version {CURRENT_VERSION})"
            ),
            Self::Corrupt(why) => write!(f, "corrupt: {why}"),
        }
    }
}

impl std::error::Error for FormatError {}

/// Reads a sidecar in any supported format.
pub(crate) fn decode(text: &str) -> Result<Sidecar, FormatError> {
    let corrupt = |why: &str| FormatError::Corrupt(why.to_owned());
    let mut document: toml::Table = toml::from_str(text)
        .map_err(|e| FormatError::Syntax(describe_toml_error(&e, Some(text))))?;

    // First, so that a newer file is reported as newer whatever else is in it.
    let version = match document.remove("version") {
        None => FormatVersion::Unversioned,
        Some(toml::Value::Integer(1)) => FormatVersion::V1,
        Some(toml::Value::Integer(2)) => FormatVersion::V2,
        Some(toml::Value::Integer(3)) => FormatVersion::V3,
        Some(toml::Value::Integer(4)) => FormatVersion::V4,
        Some(toml::Value::Integer(found)) if found > CURRENT_VERSION => {
            return Err(FormatError::Newer { found });
        }
        Some(_) => return Err(corrupt("`version` is not a format version")),
    };
    // Every writer has written the list, even when empty, so its absence means
    // the file was emptied or cut short.
    let Some(toml::Value::Array(entries)) = document.remove("peers") else {
        return Err(corrupt("no `peers` list (an empty or truncated file?)"));
    };
    let policies = match document.remove("policy") {
        None => vec![],
        // The unversioned format never had it.
        Some(value) if version != FormatVersion::Unversioned => decode_policies(value)?,
        Some(_) => return Err(corrupt("unknown key `policy`")),
    };
    if let Some(key) = document.keys().next() {
        return Err(FormatError::Corrupt(format!("unknown key `{key}`")));
    }

    let mut addresses = HashSet::new();
    let mut peers = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let peer = decode_peer(entry, version).map_err(|(address, why)| {
            let address = address.map_or_else(String::new, |a| format!(" ({a})"));
            FormatError::Corrupt(format!("peer entry {}{address}: {why}", index + 1))
        })?;
        if !addresses.insert(peer.address) {
            return Err(FormatError::Corrupt(format!(
                "two entries for peer {}",
                peer.address
            )));
        }
        peers.push(peer);
    }
    Ok(Sidecar {
        version,
        contents: Contents { peers, policies },
    })
}

fn decode_policies(value: toml::Value) -> Result<Vec<StoredPolicy>, FormatError> {
    let toml::Value::Array(entries) = value else {
        return Err(FormatError::Corrupt("`policy` is not a list".to_owned()));
    };
    let mut keys = HashSet::new();
    let mut policies = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let policy: StoredPolicy = entry.try_into().map_err(|e| {
            FormatError::Corrupt(format!(
                "policy entry {}: {}",
                index + 1,
                describe_toml_error(&e, None)
            ))
        })?;
        if !keys.insert(policy.key()) {
            return Err(FormatError::Corrupt(format!(
                "two stored {} policies for peer {}",
                policy.direction, policy.address
            )));
        }
        policies.push(policy);
    }
    Ok(policies)
}

/// One `[[peers]]` entry, or its address (if it has a readable one) and what
/// is wrong with it.
fn decode_peer(
    entry: toml::Value,
    version: FormatVersion,
) -> Result<PeerConfig, (Option<IpAddr>, String)> {
    let toml::Value::Table(table) = entry else {
        return Err((None, "not a table".to_owned()));
    };
    // Only something that parses as an address is repeated in the error.
    let address = table
        .get("address")
        .and_then(toml::Value::as_str)
        .and_then(|a| a.parse().ok());
    if let Some(key) = table.keys().find(|k| !version.allows(k)) {
        return Err((address, format!("unknown key `{key}`")));
    }
    let peer: PeerConfig = toml::Value::Table(table)
        .try_into()
        .map_err(|e| (address, describe_toml_error(&e, None)))?;
    // No writer saves AS 0 (RFC 7607 §2), so an entry with it was damaged or
    // edited by hand. `sidecar check` and `sidecar restore` refuse such a file,
    // as they did when the config parser held the rule; every other rule is
    // left to `Config::validate`, which names the sidecar.
    ironbgp_types::SpeakerAsn::try_from(peer.remote_as)
        .map_err(|e| (address, format!("remote_as: {e}")))?;
    Ok(peer)
}

/// The current format's text for `contents`.
pub(crate) fn encode(contents: &Contents) -> Result<String, FormatError> {
    #[derive(Serialize)]
    struct Document<'a> {
        version: i64,
        peers: &'a [PeerConfig],
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        policy: &'a [StoredPolicy],
    }
    // The oldest version that holds everything, so that a rollback is refused
    // only when it would lose a setting.
    let version = contents
        .peers
        .iter()
        .map(FormatVersion::needed_for)
        .max()
        .unwrap_or(FormatVersion::V1)
        .number();
    toml::to_string(&Document {
        version,
        peers: &contents.peers,
        policy: &contents.policies,
    })
    .map_err(|e| FormatError::Corrupt(format!("cannot serialise the sidecar: {e}")))
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
