//! Who may call which management RPC. No I/O and no transport types.

use std::{collections::HashSet, fmt, str::FromStr};

/// What an RPC can do to the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RpcAccess {
    /// Inspects state and changes nothing.
    Read,
    /// Changes peers, policy, originated routes or a session.
    Write,
}

/// Every RPC the management server exposes, by its HTTP/2 path.
///
/// A new RPC must be added here: `every_rpc_is_classified` compares this table
/// with the compiled service definitions. Until it is, [`required_access`]
/// treats it as [`RpcAccess::Write`].
pub(crate) const RPC_ACCESS: &[(&str, RpcAccess)] = {
    use RpcAccess::{Read, Write};
    &[
        ("/ironbgp.v1.PeerService/ListPeers", Read),
        ("/ironbgp.v1.PeerService/GetPeer", Read),
        ("/ironbgp.v1.PeerService/WatchPeers", Read),
        ("/ironbgp.v1.PeerService/AddPeer", Write),
        ("/ironbgp.v1.PeerService/RemovePeer", Write),
        // Changes no configuration, but makes the peer re-send its routes.
        ("/ironbgp.v1.PeerService/SoftReset", Write),
        // Starts a session that is held down.
        ("/ironbgp.v1.PeerService/StartPeer", Write),
        ("/ironbgp.v1.PeerService/CompleteReplay", Write),
        ("/ironbgp.v1.RibService/GetBestRoute", Read),
        ("/ironbgp.v1.RibService/ListRoutes", Read),
        ("/ironbgp.v1.RibService/ListCandidates", Read),
        ("/ironbgp.v1.RibService/WatchRoutes", Read),
        ("/ironbgp.v1.PolicyService/SetImportDefault", Write),
        ("/ironbgp.v1.PolicyService/SetExportDefault", Write),
        ("/ironbgp.v1.PolicyService/ListStoredPolicies", Read),
        // Forgets a restriction an operator set, so it changes policy.
        ("/ironbgp.v1.PolicyService/ClearStoredPolicy", Write),
        ("/ironbgp.v1.OriginationService/OriginateRoute", Write),
        ("/ironbgp.v1.OriginationService/OriginateRoutes", Write),
        (
            "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute",
            Write,
        ),
        (
            "/ironbgp.v1.OriginationService/WithdrawOriginatedRoutes",
            Write,
        ),
        (
            "/ironbgp.v1.OriginationService/OriginateUrgentRoutes",
            Write,
        ),
        ("/ironbgp.v1.OriginationService/WithdrawUrgentRoutes", Write),
        ("/ironbgp.v1.OriginationService/ListOriginatedRoutes", Read),
        ("/ironbgp.v1.OriginationService/GetOriginationLimits", Read),
        ("/ironbgp.v1.OriginationService/GetExportStatus", Read),
        ("/ironbgp.v1.RpkiService/GetRpkiStatus", Read),
        ("/ironbgp.v1.RpkiService/ValidateRoa", Read),
        ("/ironbgp.v1.DaemonService/GetFeatures", Read),
        // Only served when `reflection = true`. Describes the API, not state.
        (
            "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            Read,
        ),
    ]
};

/// The access a request for `path` needs. A path that is not in
/// [`RPC_ACCESS`] needs write access, so an unclassified RPC fails closed.
pub(crate) fn required_access(path: &str) -> RpcAccess {
    RPC_ACCESS
        .iter()
        .find(|(known, _)| *known == path)
        .map_or(RpcAccess::Write, |&(_, access)| access)
}

/// A name a client certificate carries in its Subject Alternative Name
/// extension, written `dns:<name>` or `uri:<uri>` in the configuration.
///
/// The Common Name is not used. DNS names compare without regard to case and
/// URIs byte for byte. Nothing is a pattern.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(try_from = "String")]
pub(crate) enum ClientIdentity {
    Dns(String),
    Uri(String),
}

impl ClientIdentity {
    pub(crate) fn dns(name: &str) -> Self {
        Self::Dns(name.to_ascii_lowercase())
    }

    pub(crate) fn uri(uri: &str) -> Self {
        Self::Uri(uri.to_owned())
    }
}

impl fmt::Display for ClientIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dns(name) => write!(f, "dns:{name}"),
            Self::Uri(uri) => write!(f, "uri:{uri}"),
        }
    }
}

/// Why a configured string is not a [`ClientIdentity`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IdentityError {
    UnknownKind(String),
    Empty(String),
    Whitespace(String),
    Wildcard(String),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKind(s) => {
                write!(
                    f,
                    "client identity {s:?} must start with \"dns:\" or \"uri:\""
                )
            }
            Self::Empty(s) => write!(f, "client identity {s:?} has no name"),
            Self::Whitespace(s) => write!(f, "client identity {s:?} contains whitespace"),
            Self::Wildcard(s) => write!(
                f,
                "client identity {s:?} contains '*': identities are exact names, not patterns"
            ),
        }
    }
}

impl std::error::Error for IdentityError {}

impl FromStr for ClientIdentity {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, IdentityError> {
        let (kind, name) = s
            .split_once(':')
            .ok_or_else(|| IdentityError::UnknownKind(s.to_owned()))?;
        let build: fn(&str) -> Self = match kind {
            "dns" => Self::dns,
            "uri" => Self::uri,
            _ => return Err(IdentityError::UnknownKind(s.to_owned())),
        };
        if name.is_empty() {
            return Err(IdentityError::Empty(s.to_owned()));
        }
        if name.chars().any(char::is_whitespace) {
            return Err(IdentityError::Whitespace(s.to_owned()));
        }
        if kind == "dns" && name.contains('*') {
            return Err(IdentityError::Wildcard(s.to_owned()));
        }
        Ok(build(name))
    }
}

impl TryFrom<String> for ClientIdentity {
    type Error = IdentityError;

    fn try_from(s: String) -> Result<Self, IdentityError> {
        s.parse()
    }
}

/// Why a [`AccessPolicy`] cannot be built.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PolicyError {
    /// No identity is listed, so every call would be denied.
    NoClients,
    /// One identity is in both lists, so its access is ambiguous.
    Conflict(ClientIdentity),
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoClients => f.write_str(
                "read_clients and write_clients are both empty, so every call would be denied",
            ),
            Self::Conflict(id) => write!(
                f,
                "{id} is in both read_clients and write_clients; list it once \
                 (write_clients may also read)"
            ),
        }
    }
}

impl std::error::Error for PolicyError {}

/// Why a request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denial {
    /// The connection presented no client certificate.
    NoCertificate,
    /// The certificate carries no listed identity.
    UnknownClient,
    /// The client may only read.
    ReadOnly,
}

/// The identities that may call the management API. Anything not listed is
/// denied, reads included.
#[derive(Debug)]
pub(crate) struct AccessPolicy {
    read: HashSet<ClientIdentity>,
    write: HashSet<ClientIdentity>,
}

impl AccessPolicy {
    pub(crate) fn new(
        read_clients: impl IntoIterator<Item = ClientIdentity>,
        write_clients: impl IntoIterator<Item = ClientIdentity>,
    ) -> Result<Self, PolicyError> {
        let read: HashSet<_> = read_clients.into_iter().collect();
        let write: HashSet<_> = write_clients.into_iter().collect();
        if read.is_empty() && write.is_empty() {
            return Err(PolicyError::NoClients);
        }
        if let Some(both) = read.intersection(&write).next() {
            return Err(PolicyError::Conflict(both.clone()));
        }
        Ok(Self { read, write })
    }

    /// Whether a certificate carrying `identities` may make a request that
    /// needs `access`. A certificate with several names gets the most any one
    /// of them grants.
    pub(crate) fn authorize(
        &self,
        identities: &[ClientIdentity],
        access: RpcAccess,
    ) -> Result<(), Denial> {
        if identities.iter().any(|id| self.write.contains(id)) {
            return Ok(());
        }
        if !identities.iter().any(|id| self.read.contains(id)) {
            return Err(Denial::UnknownClient);
        }
        match access {
            RpcAccess::Read => Ok(()),
            RpcAccess::Write => Err(Denial::ReadOnly),
        }
    }
}

#[cfg(test)]
mod tests {
    use prost::Message as _;

    use super::*;

    /// Every `/package.Service/Method` in the compiled protobuf definitions.
    fn compiled_rpcs() -> Vec<String> {
        let set = prost_types::FileDescriptorSet::decode(crate::proto::FILE_DESCRIPTOR_SET)
            .expect("descriptor set decodes");
        set.file
            .iter()
            .flat_map(|file| {
                file.service.iter().flat_map(move |service| {
                    service.method.iter().map(move |method| {
                        format!("/{}.{}/{}", file.package(), service.name(), method.name())
                    })
                })
            })
            .collect()
    }

    /// `ironbgp-client` is published with a copy of the schema, since a crate
    /// holds only its own files. The two are one schema, comments included:
    /// they are the API's contract.
    #[test]
    fn the_client_crate_has_the_same_schema() {
        let daemon = include_str!("../../../../proto/ironbgp/v1/management.proto");
        let client = include_str!("../../../ironbgp-client/proto/ironbgp/v1/management.proto");
        assert!(
            daemon == client,
            "copy proto/ironbgp/v1/management.proto to crates/ironbgp-client/proto"
        );
    }

    #[test]
    fn every_rpc_is_classified() {
        let compiled = compiled_rpcs();
        assert!(
            compiled.len() >= 19,
            "descriptor set lost RPCs: {compiled:?}"
        );

        let classified: HashSet<&str> = RPC_ACCESS.iter().map(|&(path, _)| path).collect();
        assert_eq!(classified.len(), RPC_ACCESS.len(), "an RPC is listed twice");

        let missing: Vec<&String> = compiled
            .iter()
            .filter(|path| !classified.contains(path.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "classify these RPCs as Read or Write in RPC_ACCESS: {missing:?}"
        );

        let stale: Vec<&&str> = classified
            .iter()
            .filter(|path| {
                !path.starts_with("/grpc.reflection.") && !compiled.iter().any(|c| c == **path)
            })
            .collect();
        assert!(stale.is_empty(), "RPC_ACCESS names no such RPC: {stale:?}");
    }

    /// The table is hand-written, so pin the write set: reclassifying a
    /// mutating RPC as a read must be a deliberate edit here too.
    #[test]
    fn mutating_rpcs_are_the_write_set() {
        let writes: Vec<&str> = RPC_ACCESS
            .iter()
            .filter(|(_, access)| *access == RpcAccess::Write)
            .map(|(path, _)| path.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(
            writes,
            [
                "AddPeer",
                "RemovePeer",
                "SoftReset",
                "StartPeer",
                "CompleteReplay",
                "SetImportDefault",
                "SetExportDefault",
                "ClearStoredPolicy",
                "OriginateRoute",
                "OriginateRoutes",
                "WithdrawOriginatedRoute",
                "WithdrawOriginatedRoutes",
                "OriginateUrgentRoutes",
                "WithdrawUrgentRoutes",
            ]
        );
    }

    #[test]
    fn an_unknown_path_needs_write_access() {
        for path in [
            "/ironbgp.v1.PeerService/Shutdown",
            "/ironbgp.v1.PeerService/listpeers",
            "/ironbgp.v1.PeerService/ListPeers/",
            "ironbgp.v1.PeerService/ListPeers",
            "/",
            "",
        ] {
            assert_eq!(required_access(path), RpcAccess::Write, "{path:?}");
        }
    }

    #[test]
    fn identities_parse() {
        assert_eq!(
            "dns:Ops.Example".parse(),
            Ok(ClientIdentity::dns("ops.example"))
        );
        assert_eq!(
            "uri:spiffe://Example/Op".parse(),
            Ok(ClientIdentity::uri("spiffe://Example/Op"))
        );
        for bad in [
            "ops.example",
            "cn:ops",
            "dns:",
            "uri:",
            "dns:a b",
            "dns:*.example",
        ] {
            assert!(bad.parse::<ClientIdentity>().is_err(), "{bad:?} parsed");
        }
    }

    fn id(s: &str) -> ClientIdentity {
        s.parse().unwrap()
    }

    fn policy() -> AccessPolicy {
        AccessPolicy::new([id("dns:viewer")], [id("dns:operator")]).unwrap()
    }

    #[test]
    fn writes_need_a_write_identity() {
        let policy = policy();
        let cases = [
            ("dns:operator", RpcAccess::Read, Ok(())),
            ("dns:operator", RpcAccess::Write, Ok(())),
            ("dns:viewer", RpcAccess::Read, Ok(())),
            ("dns:viewer", RpcAccess::Write, Err(Denial::ReadOnly)),
            ("dns:other", RpcAccess::Read, Err(Denial::UnknownClient)),
            ("dns:other", RpcAccess::Write, Err(Denial::UnknownClient)),
            // The kind is part of the identity.
            ("uri:operator", RpcAccess::Read, Err(Denial::UnknownClient)),
        ];
        for (who, access, expected) in cases {
            assert_eq!(
                policy.authorize(&[id(who)], access),
                expected,
                "{who} {access:?}"
            );
        }
        assert_eq!(
            policy.authorize(&[], RpcAccess::Read),
            Err(Denial::UnknownClient)
        );
    }

    #[test]
    fn several_names_get_the_most_any_one_grants() {
        // Whatever order the certificate lists them in.
        for names in [
            [id("dns:viewer"), id("dns:operator")],
            [id("dns:operator"), id("dns:viewer")],
        ] {
            assert_eq!(policy().authorize(&names, RpcAccess::Write), Ok(()));
        }
    }

    #[test]
    fn ambiguous_or_empty_lists_are_refused() {
        assert_eq!(
            AccessPolicy::new([], []).unwrap_err(),
            PolicyError::NoClients
        );
        // Case does not make two DNS identities.
        assert_eq!(
            AccessPolicy::new([id("dns:Ops")], [id("dns:ops")]).unwrap_err(),
            PolicyError::Conflict(id("dns:ops"))
        );
    }
}
