//! The server layer that applies an [`AccessPolicy`] to each request, before
//! any service sees it.

use std::{
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::{Either, Ready, ready};
use rustls::pki_types::CertificateDer;
use tonic::{
    Status,
    body::Body,
    transport::server::{TcpConnectInfo, TlsConnectInfo},
};
use tower_layer::Layer;
use tower_service::Service;

use super::{
    Lifecycle,
    access::{AccessPolicy, ClientIdentity, Denial, RpcAccess, required_access},
};

/// `None` lets every request through: the plaintext listener, which is only
/// reachable from this host unless the operator opted out.
#[derive(Clone)]
pub(crate) struct AccessGate(Option<Arc<AccessPolicy>>, Lifecycle);

impl AccessGate {
    pub(crate) fn new(policy: Option<Arc<AccessPolicy>>, lifecycle: Lifecycle) -> Self {
        Self(policy, lifecycle)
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
            let status = Status::unavailable("pathvectord is shutting down; no change is accepted");
            return Either::Right(ready(Ok(status.into_http())));
        }
        let Some(policy) = &self.gate.0 else {
            return Either::Left(self.inner.call(request));
        };
        let path = request.uri().path();
        let certificates = request
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .and_then(TlsConnectInfo::peer_certs);
        // The first certificate is the client's own; TLS has already verified
        // that it chains to `client_ca`.
        let identities = certificates
            .as_deref()
            .and_then(|chain| chain.first())
            .map(certificate_identities);
        let verdict = match &identities {
            None => Err(Denial::NoCertificate),
            Some(identities) => policy.authorize(identities, required_access(path)),
        };
        let Err(denial) = verdict else {
            return Either::Left(self.inner.call(request));
        };

        let names: Vec<String> = identities
            .iter()
            .flatten()
            .map(ToString::to_string)
            .collect();
        tracing::warn!(
            method = path,
            client = ?names,
            reason = ?denial,
            "management request denied"
        );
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
