//! The server layer that applies an [`AccessPolicy`] to each request, before
//! any service sees it.

use std::{
    fmt,
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::{Either, Ready, ready};
use rustls::pki_types::CertificateDer;
use tonic::{Status, body::Body};
use tower_layer::Layer;
use tower_service::Service;

use super::{
    Lifecycle,
    access::{AccessPolicy, ClientIdentity, Denial, RpcAccess, required_access},
    connections::Client,
};
use crate::supervision::log_limit::LogLimit;

/// `None` lets every request through: the plaintext listener, which is only
/// reachable from this host unless the operator opted out.
#[derive(Clone)]
pub(crate) struct AccessGate(Option<Arc<AccessPolicy>>, Lifecycle, Arc<DenialLog>);

impl AccessGate {
    pub(crate) fn new(policy: Option<Arc<AccessPolicy>>, lifecycle: Lifecycle) -> Self {
        Self(policy, lifecycle, Arc::default())
    }
}

/// Bounds the lines of denied requests, which a client can repeat at will: one
/// limiter for each reason, so that one kind does not hide another (#651).
#[derive(Default)]
struct DenialLog {
    no_certificate: LogLimit,
    unknown_client: LogLimit,
    read_only: LogLimit,
}

impl DenialLog {
    /// Counts a denial, and logs it if its limiter lets it.
    fn report(&self, denial: &Denial, method: &str, identities: Option<&[ClientIdentity]>) {
        let (label, limit) = match denial {
            Denial::NoCertificate => ("no_certificate", &self.no_certificate),
            Denial::UnknownClient => ("unknown_client", &self.unknown_client),
            Denial::ReadOnly => ("read_only", &self.read_only),
        };
        crate::metrics::on_management_request_denied(label);
        let names = Names(identities.unwrap_or_default());
        if let Some(denied) = limit.event() {
            tracing::warn!(
                method,
                client = ?names,
                reason = ?denial,
                denied,
                "management request denied"
            );
        } else {
            // As many as a client sends: DEBUG (ADR-079).
            tracing::debug!(method, client = ?names, reason = ?denial, "management request denied");
        }
    }
}

/// The names of a client, as a list, written only if the line is.
struct Names<'a>(&'a [ClientIdentity]);

impl fmt::Debug for Names<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(ToString::to_string))
            .finish()
    }
}

impl<S> Layer<S> for AccessGate {
    type Service = Gated<S>;

    fn layer(&self, inner: S) -> Gated<S> {
        Gated {
            inner,
            gate: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Gated<S> {
    inner: S,
    gate: AccessGate,
}

impl<S, B> Service<http::Request<B>> for Gated<S>
where
    S: Service<http::Request<B>, Response = http::Response<Body>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Either<S::Future, Ready<Result<S::Response, S::Error>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        // Before who is asking: a daemon that is stopping takes no change from
        // anyone, and says why, rather than leaving a caller to guess from a
        // dropped connection.
        if self.gate.1.refuses_changes()
            && required_access(request.uri().path()) == RpcAccess::Write
        {
            let status = Status::unavailable("ironbgpd is shutting down; no change is accepted");
            return Either::Right(ready(Ok(status.into_http())));
        }
        let Some(policy) = &self.gate.0 else {
            return Either::Left(self.inner.call(request));
        };
        let path = request.uri().path();
        let identities = request
            .extensions()
            .get::<Client>()
            .and_then(|client| client.identities.as_deref());
        let verdict = match identities {
            None => Err(Denial::NoCertificate),
            Some(identities) => policy.authorize(identities, required_access(path)),
        };
        let Err(denial) = verdict else {
            return Either::Left(self.inner.call(request));
        };

        self.gate.2.report(&denial, path, identities);
        let status = match denial {
            Denial::NoCertificate => Status::unauthenticated("a client certificate is required"),
            Denial::UnknownClient => {
                Status::permission_denied("this client certificate is not authorized")
            }
            Denial::ReadOnly => {
                Status::permission_denied("this client certificate has read-only access")
            }
        };
        Either::Right(ready(Ok(status.into_http())))
    }
}

/// The DNS and URI names in a certificate's Subject Alternative Name. A
/// certificate that does not parse has none, and so no access.
pub(crate) fn certificate_identities(certificate: &CertificateDer<'_>) -> Vec<ClientIdentity> {
    let Ok(parsed) = webpki::EndEntityCert::try_from(certificate) else {
        return Vec::new();
    };
    parsed
        .valid_dns_names()
        .map(ClientIdentity::dns)
        .chain(parsed.valid_uri_names().map(ClientIdentity::uri))
        .collect()
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
