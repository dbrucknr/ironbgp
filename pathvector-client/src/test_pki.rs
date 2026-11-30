//! Throwaway certificates for testing the management API's mutual TLS.
//!
//! Keys are generated in memory on every run, so no key is ever committed.
//! Not for production use: the certificates have no meaningful lifetime limit
//! and the CA key is discarded with the process.

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};

/// A certificate and its private key, both PEM.
#[derive(Clone)]
pub struct Issued {
    pub certificate: String,
    pub private_key: String,
}

/// A certificate authority that issues test certificates.
pub struct TestCa {
    certificate: String,
    issuer: Issuer<'static, KeyPair>,
}

impl TestCa {
    /// A new self-signed CA named `name`.
    ///
    /// # Panics
    ///
    /// Panics if the certificate cannot be generated.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params.distinguished_name.push(DnType::CommonName, name);
        let key = KeyPair::generate().expect("generate CA key");
        let certificate = params.self_signed(&key).expect("self-sign CA").pem();
        Self {
            certificate,
            issuer: Issuer::new(params, key),
        }
    }

    /// The CA certificate, PEM.
    #[must_use]
    pub fn certificate(&self) -> &str {
        &self.certificate
    }

    /// A server certificate valid for `names`: DNS names or IP addresses.
    ///
    /// # Panics
    ///
    /// Panics if a name is invalid or the certificate cannot be generated.
    #[must_use]
    pub fn server(&self, names: &[&str]) -> Issued {
        let names: Vec<String> = names.iter().map(|&n| n.to_owned()).collect();
        let params = CertificateParams::new(names).expect("server names");
        self.issue(params, ExtendedKeyUsagePurpose::ServerAuth)
    }

    /// A client certificate carrying the DNS name `name`.
    ///
    /// # Panics
    ///
    /// Panics if `name` is invalid or the certificate cannot be generated.
    #[must_use]
    pub fn client(&self, name: &str) -> Issued {
        let params = CertificateParams::new(vec![name.to_owned()]).expect("client name");
        self.issue(params, ExtendedKeyUsagePurpose::ClientAuth)
    }

    /// Like [`client`](Self::client), but its validity ended in 2020.
    ///
    /// # Panics
    ///
    /// Panics if `name` is invalid or the certificate cannot be generated.
    #[must_use]
    pub fn client_expired(&self, name: &str) -> Issued {
        let mut params = CertificateParams::new(vec![name.to_owned()]).expect("client name");
        params.not_before = rcgen::date_time_ymd(2019, 1, 1);
        params.not_after = rcgen::date_time_ymd(2020, 1, 1);
        self.issue(params, ExtendedKeyUsagePurpose::ClientAuth)
    }

    /// A client certificate carrying the URI name `uri`.
    ///
    /// # Panics
    ///
    /// Panics if `uri` is not ASCII or the certificate cannot be generated.
    #[must_use]
    pub fn client_uri(&self, uri: &str) -> Issued {
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::URI(uri.try_into().expect("ASCII URI"))];
        self.issue(params, ExtendedKeyUsagePurpose::ClientAuth)
    }

    /// A client certificate with a Common Name and no Subject Alternative
    /// Name.
    ///
    /// # Panics
    ///
    /// Panics if the certificate cannot be generated.
    #[must_use]
    pub fn client_with_common_name_only(&self, name: &str) -> Issued {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        self.issue(params, ExtendedKeyUsagePurpose::ClientAuth)
    }

    fn issue(&self, mut params: CertificateParams, usage: ExtendedKeyUsagePurpose) -> Issued {
        params.extended_key_usages = vec![usage];
        let key = KeyPair::generate().expect("generate key");
        let certificate = params
            .signed_by(&key, &self.issuer)
            .expect("sign certificate")
            .pem();
        Issued {
            certificate,
            private_key: key.serialize_pem(),
        }
    }
}
