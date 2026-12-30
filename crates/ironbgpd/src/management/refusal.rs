//! Refusals a program can read (ADR-099).
//!
//! A status code has several causes, and a client library can produce some of
//! them by itself. Where a controller has to tell one cause from the rest, the
//! refusal carries a message of the API as a detail, in gRPC's usual form: a
//! `google.rpc.Status` in the trailer `grpc-status-details-bin`, whose `Any`
//! names the message. The text of the status is for people only.

use prost::Message;
use prost_types::Any;
use tonic::{Code, Status};

use crate::proto;

/// The refusal `code`, with `message` for people and the detail `detail`, which
/// is the message `ironbgp.v1.<name>`, for programs.
pub(crate) fn with_detail(
    code: Code,
    message: String,
    name: &str,
    detail: &impl Message,
) -> Status {
    let details = tonic_types::pb::Status {
        code: code.into(),
        message: message.clone(),
        details: vec![Any {
            type_url: format!("type.googleapis.com/ironbgp.v1.{name}"),
            value: detail.encode_to_vec(),
        }],
    };
    Status::with_details(code, message, details.encode_to_vec().into())
}

/// Refuses a request whose field `field` names another daemon process than
/// `instance`, this one (ADR-100).
///
/// The ID is fixed for the life of the process, so one check, before anything
/// else is done for the request, holds until the request is answered, however
/// many holds of the state lock it takes.
pub(crate) fn expect_instance(
    field: &str,
    expected: &str,
    instance: &str,
    then: &str,
) -> Result<(), Status> {
    if expected.is_empty() {
        return Err(Status::invalid_argument(format!(
            "{field} is empty: read it from ListOriginatedRoutes"
        )));
    }
    if expected == instance {
        return Ok(());
    }
    Err(with_detail(
        Code::FailedPrecondition,
        format!("{field} is not this process's: the daemon restarted, {then}"),
        "WrongDaemonInstance",
        &proto::WrongDaemonInstance {
            daemon_instance_id: instance.to_owned(),
        },
    ))
}
