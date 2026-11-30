//! Mutual TLS for the connection to the daemon.

use std::{fmt, path::Path};

use tonic::transport::{Certificate, ClientTlsConfig, Identity};

use crate::error::ConnectError;

/// What a client needs for a daemon with `[daemon.management.tls]`: the CA
/// that signed the daemon's certificate, and its own certificate and key.
///
/// All three are PEM. `Debug` does not print them.
#[derive(Clone)]
pub struct ClientTls {
    ca: Vec<u8>,
    certificate: Vec<u8>,
    private_key: Vec<u8>,
    server_name: Option<String>,
}

impl ClientTls {
    /// From PEM already in memory.
    #[must_use]
    pub fn from_pem(
        ca: impl Into<Vec<u8>>,
        certificate: impl Into<Vec<u8>>,
        private_key: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            ca: ca.into(),
            certificate: certificate.into(),
            private_key: private_key.into(),
            server_name: None,
        }
    }

    /// From PEM files.
    ///
    /// # Errors
    ///
    /// Returns [`ConnectError::Tls`] if a file cannot be read.
    pub fn from_files(
        ca: impl AsRef<Path>,
        certificate: impl AsRef<Path>,
        private_key: impl AsRef<Path>,
    ) -> Result<Self, ConnectError> {
        let read = |path: &Path| {
            std::fs::read(path)
                .map_err(|e| ConnectError::Tls(format!("cannot read {}: {e}", path.display())))
        };
        Ok(Self::from_pem(
            read(ca.as_ref())?,
            read(certificate.as_ref())?,
            read(private_key.as_ref())?,
        ))
    }

    /// Verify the daemon's certificate against `name` instead of the host in
    /// the endpoint URI.
    #[must_use]
    pub fn with_server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self
    }

    pub(crate) fn config(&self) -> ClientTlsConfig {
        let config = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&self.ca))
            .identity(Identity::from_pem(&self.certificate, &self.private_key));
        match &self.server_name {
            Some(name) => config.domain_name(name.clone()),
            None => config,
        }
    }
}

impl fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientTls")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}
