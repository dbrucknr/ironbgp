//! What a refusal says to a program: the details of a status.

use prost::Message;
use tonic::Status;

use crate::{
    error::ClientError,
    proto,
    types::{DaemonInstanceId, ExceededOriginationLimit, OriginationLimitExceeded},
};

/// The detail `ironbgp.v1.<name>` of `status`. `None` without one, or if it
/// cannot be read: the status then means what its code says.
fn detail<M: Message + Default>(status: &Status, name: &str) -> Option<M> {
    let details = tonic_types::pb::Status::decode(status.details()).ok()?;
    details.details.iter().find_map(|any| {
        // "The last segment of the URL's path must represent the fully
        // qualified name of the type" (google.protobuf.Any).
        let (_, full_name) = any.type_url.rsplit_once('/')?;
        (full_name.strip_prefix("ironbgp.v1.") == Some(name))
            .then(|| M::decode(any.value.as_slice()).ok())?
    })
}

impl ClientError {
    /// The limits on originated routes that a refused origination would have
    /// passed, if that is why it was refused: nothing of it was applied, and
    /// sending it again does not help until routes are withdrawn.
    ///
    /// `None` for every other error. Ask this rather than compare the code with
    /// `RESOURCE_EXHAUSTED`, which a gRPC library can also produce by itself. A
    /// daemon too old for
    /// [`DaemonClient::origination_limits`](crate::DaemonClient::origination_limits)
    /// does not say, and gives `None` too.
    #[must_use]
    pub fn origination_limit_exceeded(&self) -> Option<OriginationLimitExceeded> {
        let Self::Rpc(status) = self else {
            return None;
        };
        let wire: proto::OriginationLimitExceeded = detail(status, "OriginationLimitExceeded")?;
        let limit = |l: proto::ExceededOriginationLimit| ExceededOriginationLimit {
            max_routes: l.max_routes,
            originated: l.originated,
            in_progress: l.in_progress,
            would_add: l.would_add,
        };
        Some(OriginationLimitExceeded {
            daemon_instance_id: DaemonInstanceId(wire.daemon_instance_id),
            ipv4: wire.ipv4.map(limit),
            ipv6: wire.ipv6.map(limit),
        })
    }

    /// The daemon process that answered, if the call was refused because it
    /// named another: one set with
    /// [`DaemonClient::expect_daemon_instance`](crate::DaemonClient::expect_daemon_instance),
    /// or given to [`DaemonClient::complete_replay`](crate::DaemonClient::complete_replay).
    /// Nothing of the call was applied. The daemon restarted, so every route
    /// originated before is gone: originate the whole set again.
    ///
    /// `None` for every other error, such as the other `FAILED_PRECONDITION` of
    /// an origination, a next hop required exactly that a peer would not be sent.
    #[must_use]
    pub fn wrong_daemon_instance(&self) -> Option<DaemonInstanceId> {
        let Self::Rpc(status) = self else {
            return None;
        };
        let wire: proto::WrongDaemonInstance = detail(status, "WrongDaemonInstance")?;
        Some(DaemonInstanceId(wire.daemon_instance_id))
    }
}

#[cfg(test)]
mod tests {
    use prost_types::Any;
    use tonic::Code;

    use super::*;

    /// A refusal with `details`, each a type URL and a value.
    fn refusal(details: &[(&str, Vec<u8>)]) -> ClientError {
        let status = tonic_types::pb::Status {
            code: Code::ResourceExhausted.into(),
            message: String::new(),
            details: details
                .iter()
                .map(|(url, value)| Any {
                    type_url: (*url).to_owned(),
                    value: value.clone(),
                })
                .collect(),
        };
        ClientError::Rpc(Status::with_details(
            Code::ResourceExhausted,
            "",
            status.encode_to_vec().into(),
        ))
    }

    fn wire() -> Vec<u8> {
        proto::OriginationLimitExceeded {
            daemon_instance_id: "one".to_owned(),
            ipv4: None,
            ipv6: Some(proto::ExceededOriginationLimit {
                max_routes: 10,
                originated: 7,
                in_progress: 2,
                would_add: 3,
            }),
        }
        .encode_to_vec()
    }

    const URL: &str = "type.googleapis.com/ironbgp.v1.OriginationLimitExceeded";

    #[test]
    fn the_detail_is_read_wherever_it_stands() {
        let expected = OriginationLimitExceeded {
            daemon_instance_id: DaemonInstanceId("one".to_owned()),
            ipv4: None,
            ipv6: Some(ExceededOriginationLimit {
                max_routes: 10,
                originated: 7,
                in_progress: 2,
                would_add: 3,
            }),
        };
        for details in [
            vec![(URL, wire())],
            vec![("type.googleapis.com/other.Kind", vec![1]), (URL, wire())],
            // Only the last segment of the URL names the type.
            vec![(
                "example.net/types/ironbgp.v1.OriginationLimitExceeded",
                wire(),
            )],
        ] {
            let error = refusal(&details);
            assert_eq!(
                error.origination_limit_exceeded().as_ref(),
                Some(&expected),
                "{details:?}"
            );
        }
    }

    /// Each refusal is known by its own detail, and by nothing else.
    #[test]
    fn another_process_is_told_apart_from_other_failed_preconditions() {
        let wrong = proto::WrongDaemonInstance {
            daemon_instance_id: "two".to_owned(),
        }
        .encode_to_vec();
        let url = "type.googleapis.com/ironbgp.v1.WrongDaemonInstance";
        let error = refusal(&[(url, wrong)]);
        assert_eq!(
            error.wrong_daemon_instance(),
            Some(DaemonInstanceId("two".to_owned()))
        );
        assert_eq!(error.origination_limit_exceeded(), None);
        for error in [
            refusal(&[(URL, wire())]),
            ClientError::Rpc(Status::failed_precondition("exact next hop")),
            ClientError::Unsupported("x"),
        ] {
            assert_eq!(error.wrong_daemon_instance(), None, "{error:?}");
        }
    }

    #[test]
    fn any_other_error_is_not_the_limit() {
        for error in [
            refusal(&[]),
            refusal(&[("type.googleapis.com/ironbgp.v1.OriginationLimit", wire())]),
            refusal(&[("type.googleapis.com/other.OriginationLimitExceeded", wire())]),
            refusal(&[("ironbgp.v1.OriginationLimitExceeded", wire())]),
            // Not a message of that type: field 1 cut short.
            refusal(&[(URL, vec![0x0a, 0xff])]),
            ClientError::Rpc(Status::resource_exhausted("a message over a limit")),
            ClientError::Rpc(Status::with_details(
                Code::ResourceExhausted,
                "",
                vec![0xff; 8].into(),
            )),
            ClientError::Unsupported("x"),
        ] {
            assert_eq!(error.origination_limit_exceeded(), None, "{error:?}");
        }
    }
}
