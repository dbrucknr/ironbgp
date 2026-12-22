//! The TCP MD5 password through the public API of `ironbgp-client`: it
//! never appears in diagnostic output (issue #118), and it reaches the server
//! byte for byte.
//!
//! RFC 2385 authenticates a BGP session with a secret that both ends share.

use std::time::Duration;

use ironbgp_client::{
    IronbgpClient,
    types::{AddPeerParams, Md5Password},
};
use proptest::prelude::*;
use tokio::sync::mpsc;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

/// A synthetic key, distinctive enough that a substring match is meaningful.
const KEY: &str = "hunter2-synthetic-key";

fn params(md5_password: Option<Md5Password>) -> AddPeerParams {
    AddPeerParams {
        address: "10.0.0.1".parse().unwrap(),
        remote_as: 65001,
        port: None,
        import_default: None,
        export_default: None,
        md5_password,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        advertisement_interval: None,
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
    }
}

/// Every way of `Debug`-formatting parameters: alone, nested, and alternate.
fn debug_forms(p: &AddPeerParams) -> [String; 4] {
    let nested = vec![Some(p.clone())];
    [
        format!("{p:?}"),
        format!("{p:#?}"),
        format!("{nested:?}"),
        format!("{nested:#?}"),
    ]
}

/// Any valid password: 1 to 80 bytes of any text, including quotes,
/// backslashes, control characters, NUL and multi-byte characters.
fn any_password() -> impl Strategy<Value = Md5Password> {
    proptest::collection::vec(any::<char>(), 1..=80).prop_map(|chars| {
        let mut text = String::new();
        for c in chars {
            if text.len() + c.len_utf8() > Md5Password::MAX_LEN {
                break;
            }
            text.push(c);
        }
        Md5Password::new(text).expect("1..=80 bytes")
    })
}

// ── Diagnostics ───────────────────────────────────────────────────────────────

#[test]
fn debug_of_add_peer_params_never_contains_the_key() {
    for out in debug_forms(&params(Some(KEY.parse().unwrap()))) {
        assert!(!out.contains(KEY), "key leaked into Debug output: {out}");
        assert!(out.contains("<redacted>"), "no redaction marker: {out}");
    }
}

#[test]
fn debug_of_add_peer_params_still_shows_that_md5_is_unset() {
    for out in debug_forms(&params(None)) {
        assert!(out.contains("None"), "{out}");
        assert!(!out.contains("<redacted>"), "{out}");
    }
}

proptest! {
    /// Non-interference: the `Debug` output is the same for every password,
    /// so it carries nothing about any of them, not even the length. (A
    /// substring check cannot say this for a key such as `"a"`, which occurs
    /// in the field names.)
    #[test]
    fn prop_debug_output_does_not_depend_on_the_key(password in any_password()) {
        let reference = params(Some("reference".parse().unwrap()));
        prop_assert_eq!(debug_forms(&params(Some(password))), debug_forms(&reference));
    }
}

// ── The value on the wire ─────────────────────────────────────────────────────

/// The generated server, to read the request exactly as the daemon would.
mod proto {
    // `dead_code`: a message that only a refusal carries is used by no RPC.
    #![allow(clippy::all, dead_code, clippy::pedantic, unused_qualifications)]
    tonic::include_proto!("ironbgp.v1");
}

use proto::peer_service_server::{PeerService, PeerServiceServer};

/// Records the `md5_password` field of each `AddPeer` request.
struct CapturingPeer(mpsc::UnboundedSender<String>);

#[tonic::async_trait]
impl PeerService for CapturingPeer {
    async fn add_peer(
        &self,
        request: Request<proto::AddPeerRequest>,
    ) -> Result<Response<proto::AddPeerResponse>, Status> {
        self.0.send(request.into_inner().md5_password).unwrap();
        Ok(Response::new(proto::AddPeerResponse::default()))
    }

    async fn list_peers(
        &self,
        _: Request<proto::ListPeersRequest>,
    ) -> Result<Response<proto::ListPeersResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_peer(
        &self,
        _: Request<proto::GetPeerRequest>,
    ) -> Result<Response<proto::PeerState>, Status> {
        Err(Status::unimplemented("not used"))
    }

    type WatchPeersStream = futures::stream::Empty<Result<proto::PeerEvent, Status>>;

    async fn watch_peers(
        &self,
        _: Request<proto::WatchPeersRequest>,
    ) -> Result<Response<Self::WatchPeersStream>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn remove_peer(
        &self,
        _: Request<proto::RemovePeerRequest>,
    ) -> Result<Response<proto::RemovePeerResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn complete_replay(
        &self,
        _: Request<proto::CompleteReplayRequest>,
    ) -> Result<Response<proto::CompleteReplayResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn soft_reset(
        &self,
        _: Request<proto::SoftResetRequest>,
    ) -> Result<Response<proto::SoftResetResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn start_peer(
        &self,
        _: Request<proto::StartPeerRequest>,
    ) -> Result<Response<proto::StartPeerResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn capturing_server() -> (IronbgpClient, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PeerServiceServer::new(CapturingPeer(tx)))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    let client = IronbgpClient::connect(format!("http://{addr}")).expect("connect");
    (client, rx)
}

/// Redaction is for diagnostics only: the server receives the password
/// unchanged, at both ends of the length range, and `None` stays proto3's
/// unset string.
#[tokio::test]
async fn the_server_receives_the_password_unchanged() {
    let (mut client, mut received) = capturing_server().await;
    let eighty_bytes = "é".repeat(40);
    for sent in [
        Some("k"),
        Some(KEY),
        Some(" spaces and \"quotes\" \\ \n\0 kept "),
        Some(eighty_bytes.as_str()),
        None,
    ] {
        let password = sent.map(|s| Md5Password::new(s).unwrap());
        client.add_peer(params(password)).await.expect("add_peer");
        assert_eq!(received.recv().await.unwrap(), sent.unwrap_or(""));
    }
}

// ── Serde (optional feature) ──────────────────────────────────────────────────

#[cfg(feature = "serde")]
mod serde_policy {
    use super::*;

    /// Serializing is how configuration is saved, so it keeps the password,
    /// as a plain string, and loading it gives the same parameters back.
    #[test]
    fn parameters_round_trip_with_the_password_in_clear_text() {
        let original = params(Some(KEY.parse().unwrap()));
        let json = serde_json::to_value(&original).unwrap();
        assert_eq!(json["md5_password"], KEY);
        let loaded: AddPeerParams = serde_json::from_value(json).unwrap();
        assert_eq!(loaded, original);
    }

    #[test]
    fn unset_password_round_trips() {
        let json = serde_json::to_string(&params(None)).unwrap();
        let loaded: AddPeerParams = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.md5_password, None);
    }

    /// Loading applies the constructor's checks, and no error quotes the input.
    #[test]
    fn invalid_passwords_are_rejected_without_being_echoed() {
        let valid = serde_json::to_string(&params(Some("placeholder".parse().unwrap()))).unwrap();
        let long = format!("\"{KEY}{}\"", "x".repeat(80));
        for (value, secret) in [
            ("\"\"", None),
            (long.as_str(), Some(KEY)),
            ("73556120071", Some("73556120071")),
            ("-73556120071", Some("73556120071")),
            ("73556120071.5", Some("73556120071")),
            ("[\"hunter2-synthetic-key\"]", Some(KEY)),
        ] {
            let json = valid.replace("\"placeholder\"", value);
            let err = serde_json::from_str::<AddPeerParams>(&json).expect_err(value);
            if let Some(secret) = secret {
                assert!(!err.to_string().contains(secret), "leaked: {err}");
            }
        }
    }
}
