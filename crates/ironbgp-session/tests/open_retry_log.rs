//! What a session logs when the peer refuses its Capabilities parameter (RFC
//! 5492 §3): that it sends an OPEN without it, or why it does not. Both lose
//! something the operator has to hear of: every capability, or the session.
//!
//! A test binary of its own, holding this one test, for the reason given in
//! `send_hold_log.rs`.

use std::io::Write;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use ironbgp_session::fsm::{Fsm, FsmConfig, FsmInput, SendHoldTime};
use ironbgp_session::message::{
    BgpMessage, Capability, NotificationError, NotificationMessage, OpenMsgError,
};
use ironbgp_types::Role;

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

/// The WARN lines of a session whose first OPEN is refused, up to its second.
fn warnings(log: &Captured, capabilities: Vec<Capability>) -> Vec<String> {
    let mut fsm = Fsm::new(FsmConfig {
        local_as: 65001,
        public_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities,
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        send_hold_time: SendHoldTime::default(),
    });
    log.0.lock().unwrap().clear();
    for input in [
        FsmInput::ManualStart,
        FsmInput::TcpConnected,
        FsmInput::MessageReceived(BgpMessage::Notification(NotificationMessage {
            error: NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
            data: vec![],
        })),
        FsmInput::IdleHoldTimerExpired,
        FsmInput::TcpConnected,
    ] {
        fsm.process(input);
    }
    String::from_utf8(log.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter(|line| line.contains("WARN"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_refusal_of_the_capabilities_is_logged_with_what_it_led_to() {
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let retried = warnings(&log, vec![Capability::RouteRefresh]);
    assert_eq!(retried.len(), 1, "{retried:?}");
    assert!(retried[0].contains("sending one OPEN without it"));
    assert!(retried[0].contains("RouteRefresh"), "names what is lost");

    let kept = warnings(&log, vec![Capability::Role(Role::Customer)]);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].contains("still sending it"));
    assert!(kept[0].contains("a BGP Role is configured"), "says why");
}
