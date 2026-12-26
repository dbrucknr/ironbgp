//! The controller's side: requests over the management API, and a record of
//! each with what the daemon answered.

use std::{
    net::IpAddr,
    ops::Range,
    time::{Duration, Instant},
};

use ironbgp_client::{
    IronbgpClient,
    error::ClientError,
    types::{NextHopRequirement, Origin, OriginateRouteParams},
};

use crate::{
    daemon::ASN,
    ledger::{Outcome, Request, Set, Want},
    wire::Prefix,
    workload::{Afi, cidr},
};

/// The next hop IPv4 routes are originated with. It must resolve on the host
/// (RFC 4271 §9.1.2.1), though the eBGP peer is sent the daemon's own address.
pub const NEXT_HOP: &str = "192.0.2.1";

/// The community of attribute variant `v`: 65002:666 and up. The variants
/// differ in nothing else.
pub fn community(v: u8) -> u32 {
    (ASN << 16) + 666 + u32::from(v)
}

fn route(p: Prefix, v: u8) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: cidr(p),
        next_hop: match p.0 {
            IpAddr::V4(_) => NEXT_HOP.into(),
            // From this speaker: no IPv6 route to resolve is needed.
            IpAddr::V6(_) => String::new(),
        },
        origin: Origin::Igp,
        communities: vec![community(v)],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        // Sent with the daemon's own address toward the eBGP peer.
        next_hop_requirement: NextHopRequirement::ExportPolicy,
    }
}

/// What an answer says about the request. The codes are the ones ironbgpd
/// documents as refusing before it applies anything; any other error may have
/// come after some of it was applied, or from the transport.
fn outcome(answer: Result<Result<(), ClientError>, tokio::time::error::Elapsed>) -> Outcome {
    use tonic::Code;
    match answer {
        Ok(Ok(())) => Outcome::Applied,
        Err(_) => Outcome::Unknown("no answer in time".into()),
        Ok(Err(ClientError::Rpc(s))) => {
            // "transport error" alone does not say who ended the connection.
            let mut text = format!("{:?}: {}", s.code(), s.message());
            let mut cause = std::error::Error::source(&s);
            while let Some(e) = cause {
                text = format!("{text}: {e}");
                cause = e.source();
            }
            match s.code() {
                Code::ResourceExhausted
                | Code::InvalidArgument
                | Code::FailedPrecondition
                | Code::OutOfRange
                | Code::Aborted => Outcome::Refused(text),
                _ => Outcome::Unknown(text),
            }
        }
        Ok(Err(e)) => Outcome::Unknown(e.to_string()),
    }
}

/// The pause before a change the daemon was too busy for is sent again.
const AGAIN: Duration = Duration::from_millis(5);

/// Originates or withdraws one route. While the daemon answers `ABORTED`, which
/// from this API means "nothing was applied; send it again" (ADR-096), the
/// request is sent again, as a controller must: a withdrawal given up would
/// leave the route in place. The time that takes is part of the change's.
pub async fn change(c: &mut IronbgpClient, p: Prefix, want: Want, limit: Duration) -> Outcome {
    let call = async {
        loop {
            let answer = match want {
                Some(v) => c.originate_route(route(p, v)).await.map(|_| ()),
                None => c.withdraw_originated_route(&cidr(p)).await,
            };
            match answer {
                Err(ClientError::Rpc(s)) if s.code() == tonic::Code::Aborted => {
                    tokio::time::sleep(AGAIN).await;
                }
                answer => return answer,
            }
        }
    };
    outcome(tokio::time::timeout(limit, call).await)
}

/// How a connection sends.
#[derive(Clone, Copy)]
pub struct Sending {
    pub afi: Afi,
    /// Routes in a request.
    pub batch: u32,
    /// How long to wait for an answer.
    pub limit: Duration,
}

/// Originates or withdraws `range` of `set`, one request after another, each
/// sent as soon as the last is answered.
pub async fn send(
    c: &mut IronbgpClient,
    how: Sending,
    set: Set,
    range: Range<u32>,
    want: Want,
) -> Vec<Request> {
    let mut out = Vec::new();
    let mut from = range.start;
    while from < range.end {
        let to = range.end.min(from.saturating_add(how.batch));
        let prefixes = (from..to).map(|i| set.prefix(how.afi, i));
        // Built first: the request starts when it can be sent.
        let call = match want {
            Some(v) => Batch::Originate(prefixes.map(|p| route(p, v)).collect()),
            None => Batch::Withdraw(prefixes.map(cidr).collect()),
        };
        let sent = Instant::now();
        let answer = tokio::time::timeout(how.limit, call.send(c)).await;
        out.push(Request {
            set,
            range: from..to,
            want,
            sent,
            answered: Instant::now(),
            outcome: outcome(answer),
        });
        from = to;
    }
    out
}

enum Batch {
    Originate(Vec<OriginateRouteParams>),
    Withdraw(Vec<String>),
}

impl Batch {
    async fn send(self, c: &mut IronbgpClient) -> Result<(), ClientError> {
        match self {
            Batch::Originate(routes) => {
                let asked = routes.len();
                let done = c.originate_routes(routes).await?.count;
                if done as usize == asked {
                    return Ok(());
                }
                let short = format!("{done} of {asked} routes accepted, without an error");
                Err(tonic::Status::data_loss(short).into())
            }
            Batch::Withdraw(prefixes) => c.withdraw_originated_routes(prefixes).await.map(|_| ()),
        }
    }
}
