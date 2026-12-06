//! How the CLI reaches the daemon: plaintext, or mutual TLS.

use pathvector_client::{ClientTls, PathvectorClient, error::ConnectError};

use crate::{cli::Cli, error::CliError};

/// The transport the command line asks for.
#[derive(Debug, Clone)]
pub enum Transport {
    Plaintext,
    MutualTls(ClientTls),
}

impl Transport {
    /// Reads the `--tls-*` files. The three go together: a partial set is an
    /// error rather than a quiet fall back to plaintext.
    pub fn from_args(args: &Cli) -> Result<Self, CliError> {
        let tls_requested = args.tls_ca.is_some()
            || args.tls_cert.is_some()
            || args.tls_key.is_some()
            || args.tls_server_name.is_some();
        if !tls_requested {
            return Ok(Self::Plaintext);
        }
        let (Some(ca), Some(cert), Some(key)) = (&args.tls_ca, &args.tls_cert, &args.tls_key)
        else {
            return Err(ConnectError::Tls(
                "--tls-ca, --tls-cert and --tls-key are needed together".to_owned(),
            )
            .into());
        };
        let mut tls = ClientTls::from_files(ca, cert, key)?;
        if let Some(name) = &args.tls_server_name {
            tls = tls.with_server_name(name.clone());
        }
        Ok(Self::MutualTls(tls))
    }

    pub fn connect(&self, address: &str) -> Result<PathvectorClient, CliError> {
        match self {
            Self::Plaintext => PathvectorClient::connect(address),
            Self::MutualTls(tls) => PathvectorClient::connect_tls(address, tls),
        }
        .map_err(CliError::from)
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use pathvector_client::test_pki::TestCa;

    use super::*;

    fn parse(extra: &[&str]) -> Cli {
        let mut argv = vec!["pathvector"];
        argv.extend_from_slice(extra);
        argv.extend_from_slice(&["peer", "list"]);
        Cli::parse_from(argv)
    }

    #[test]
    fn no_tls_flags_means_plaintext() {
        let transport = Transport::from_args(&parse(&[])).unwrap();
        assert!(matches!(transport, Transport::Plaintext));
    }

    #[test]
    fn a_partial_set_of_tls_flags_is_an_error() {
        for flags in [
            &["--tls-ca", "ca.pem"][..],
            &["--tls-cert", "c.pem", "--tls-key", "c.key"],
            &["--tls-server-name", "daemon.example"],
        ] {
            let error = Transport::from_args(&parse(flags)).unwrap_err();
            assert!(error.to_string().contains("needed together"), "{error}");
        }
    }

    #[tokio::test]
    async fn tls_flags_need_an_https_address() {
        let ca = TestCa::new("cli test CA");
        let client = ca.client("operator.example");
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let ca_path = write("ca.pem", ca.certificate());
        let cert_path = write("client.pem", &client.certificate);
        let key_path = write("client.key", &client.private_key);

        let args = parse(&[
            "--tls-ca",
            &ca_path,
            "--tls-cert",
            &cert_path,
            "--tls-key",
            &key_path,
        ]);
        let transport = Transport::from_args(&args).unwrap();
        assert!(transport.connect("https://127.0.0.1:50051").is_ok());
        let error = transport
            .connect("http://127.0.0.1:50051")
            .err()
            .expect("plaintext URL with TLS flags");
        assert!(error.to_string().contains("not an https://"), "{error}");
    }

    #[test]
    fn a_missing_file_is_reported_by_name() {
        let args = parse(&[
            "--tls-ca",
            "/nonexistent/ca.pem",
            "--tls-cert",
            "/nonexistent/client.pem",
            "--tls-key",
            "/nonexistent/client.key",
        ]);
        let error = Transport::from_args(&args).unwrap_err();
        assert!(error.to_string().contains("/nonexistent/ca.pem"), "{error}");
    }
}
