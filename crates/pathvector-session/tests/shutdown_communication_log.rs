//! What is logged for a received Shutdown Communication (RFC 9003 §2, §4, §6;
//! RFC 8538 §5.2), over real loopback TCP.
//!
//! A test binary of its own, holding one test: see `send_hold_log.rs`.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use pathvector_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, NotificationMessage, OpenMessage,
};
use pathvector_session::transport::{
    IdleHoldPolicy, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
    SpawnedSessionHandle, spawn,
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// The lines about a shutdown communication.
    fn communications(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|l| l.contains("shutdown communication"))
            .map(str::to_owned)
            .collect()
    }
}

fn config(peer_addr: SocketAddr) -> SessionConfig {
    SessionConfig {
        ttl: pathvector_session::transport::ttl::SessionTtl::OsDefault,
        close_drains: pathvector_session::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        peer_addr,
        tcp_md5: None,
        idle_hold: IdleHoldPolicy::default(),
        connect_retry_time: Duration::from_secs(120),
        send_hold_time: pathvector_session::fsm::SendHoldTime::default(),
    }
}

fn peer_open() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002)],
    })
}

fn cease(subcode: CeaseError, data: &[u8]) -> Vec<u8> {
    BgpMessage::Notification(NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: data.to_vec(),
    })
    .encode()
}

async fn message_type(stream: &mut TcpStream) -> u8 {
    tokio::time::timeout(TIMEOUT, async {
        let mut header = [0u8; 19];
        stream.read_exact(&mut header).await.unwrap();
        let length = usize::from(u16::from_be_bytes([header[16], header[17]]));
        let mut body = vec![0; length - header.len()];
        stream.read_exact(&mut body).await.unwrap();
        header[18]
    })
    .await
    .expect("timed out waiting for the session")
}

/// Everything the session sends until it closes the connection.
async fn until_closed(stream: &mut TcpStream) -> Vec<u8> {
    let mut rest = Vec::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut rest))
        .await
        .expect("the connection was left open")
        .unwrap();
    rest
}

/// A session that has dialled, and the peer's end of that connection with the
/// session's OPEN read.
async fn dialled() -> (SpawnedSessionHandle, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = spawn(config(listener.local_addr().unwrap()));
    handle.start().await;
    let (mut stream, _) = tokio::time::timeout(TIMEOUT, listener.accept())
        .await
        .expect("the session never dialled")
        .unwrap();
    assert_eq!(message_type(&mut stream).await, 1);
    (handle, stream)
}

/// What is logged when an Established session receives a Cease `subcode` with
/// `data`.
async fn logged(log: &Captured, subcode: CeaseError, data: &[u8]) -> Vec<String> {
    let (mut handle, mut peer) = dialled().await;
    peer.write_all(&peer_open().encode()).await.unwrap();
    assert_eq!(message_type(&mut peer).await, 4);
    peer.write_all(&BgpMessage::Keepalive.encode())
        .await
        .unwrap();
    let event = tokio::time::timeout(TIMEOUT, handle.next_event()).await;
    assert!(
        matches!(event, Ok(Some(SessionEvent::Established(_)))),
        "{event:?}"
    );

    log.clear();
    peer.write_all(&cease(subcode, data)).await.unwrap();
    let event = tokio::time::timeout(TIMEOUT, handle.next_event()).await;
    assert!(
        matches!(event, Ok(Some(SessionEvent::Terminated(_)))),
        "{event:?}"
    );
    // RFC 9003 §3: a receiver "is unable to acknowledge the receipt".
    assert_eq!(until_closed(&mut peer).await, Vec::<u8>::new());
    log.communications()
}

#[tokio::test]
async fn received_shutdown_communications_are_logged() {
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // Administrative Shutdown and Administrative Reset.
    for subcode in [
        CeaseError::AdministrativeShutdown,
        CeaseError::AdministrativeReset,
    ] {
        let lines = logged(&log, subcode, b"\x0bmaintenance").await;
        assert_eq!(lines.len(), 1, "{subcode:?}: {lines:?}");
        assert!(lines[0].contains("INFO"), "{}", lines[0]);
        assert!(lines[0].contains("\"maintenance\""), "{}", lines[0]);
    }

    // Inside a Hard Reset (RFC 8538 §5.2).
    let lines = logged(&log, CeaseError::HardReset, b"\x06\x02\x0bmaintenance").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("\"maintenance\""), "{}", lines[0]);

    // A line break, an escape sequence and a bidirectional override stay on
    // the one line, escaped.
    let forged = "a\nERROR forged\u{1b}[2J\u{202e}";
    let data = [
        &[u8::try_from(forged.len()).unwrap()][..],
        forged.as_bytes(),
    ]
    .concat();
    let lines = logged(&log, CeaseError::AdministrativeShutdown, &data).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(r#""a\nERROR forged\u{1b}[2J\u{202e}""#),
        "{}",
        lines[0]
    );

    // A Length past the data: reported, in hexadecimal, never as text.
    let lines = logged(&log, CeaseError::AdministrativeShutdown, b"\x0ahi!").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("WARN"), "{}", lines[0]);
    assert!(lines[0].contains("declared=10"), "{}", lines[0]);
    assert!(lines[0].contains("686921"), "{}", lines[0]);
    assert!(!lines[0].contains("hi!"), "{}", lines[0]);

    // Not UTF-8 (§4).
    let lines = logged(&log, CeaseError::AdministrativeReset, b"\x02\xc0\xaf").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not valid UTF-8"), "{}", lines[0]);
    assert!(lines[0].contains("c0af"), "{}", lines[0]);

    // No communication: a zero Length, no data, or a subcode that has none.
    for (subcode, data) in [
        (CeaseError::AdministrativeShutdown, &b"\x00"[..]),
        (CeaseError::AdministrativeShutdown, b""),
        (CeaseError::PeerDeconfigured, b"\x03bye"),
    ] {
        let lines = logged(&log, subcode, data).await;
        assert!(lines.is_empty(), "{subcode:?} {data:?}: {lines:?}");
    }

    // On a second connection staged for collision resolution (RFC 4271 §6.8).
    let (handle, _primary) = dialled().await;
    let inbound = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (candidate, accepted) = tokio::join!(
        TcpStream::connect(inbound.local_addr().unwrap()),
        inbound.accept()
    );
    log.clear();
    handle
        .stop_sender()
        .send(SessionCommand::IncomingConnection(accepted.unwrap().0))
        .await
        .unwrap();
    let mut candidate = candidate.unwrap();
    assert_eq!(message_type(&mut candidate).await, 1);
    candidate
        .write_all(&cease(
            CeaseError::AdministrativeShutdown,
            b"\x0bmaintenance",
        ))
        .await
        .unwrap();
    until_closed(&mut candidate).await;
    let lines = log.communications();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("\"maintenance\""), "{}", lines[0]);
}
