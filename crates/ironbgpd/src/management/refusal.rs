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
