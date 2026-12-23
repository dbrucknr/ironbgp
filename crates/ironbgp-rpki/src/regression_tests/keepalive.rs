//! TCP keep-alive on the connection to the cache (issue #408).
//!
//! RFC 8210 §9 (RFC 6810 §7 has the same sentence): "To reduce exposure to
//! dropped but non-terminated sessions, both caches and routers SHOULD enable
//! keep-alives when available in the chosen transport protocol."
//!
//! The times are this client's: the first probe after 60 s of silence, then
//! one every 10 s, and the connection is given up when 6 go unanswered. They
//! are written out here, not taken from the code.

use super::*;

/// What the kernel holds for a connection the client's own connector opened.
#[tokio::test]
async fn a_cache_connection_has_keepalive_with_short_times() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stream = crate::client::connect_to_cache("127.0.0.1", port)
        .await
        .unwrap();
    let socket = socket2::SockRef::from(&stream);
    assert!(socket.keepalive().unwrap(), "SO_KEEPALIVE");
    assert_eq!(
        socket.tcp_keepalive_time().unwrap(),
        Duration::from_secs(60)
    );
    assert_eq!(
        socket.tcp_keepalive_interval().unwrap(),
        Duration::from_secs(10)
    );
    assert_eq!(socket.tcp_keepalive_retries().unwrap(), 6);
}

/// The effect, on the connection a running client opened: once the session is
/// idle, the kernel's keep-alive timer is set on it and due within 60 s.
/// Without keep-alive no timer runs on an idle connection, and with Linux's
/// default times it would be due in two hours.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_idle_session_of_a_running_client_has_its_keepalive_timer_set() {
    let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
    let cache = MockCache::spawn(move |_, mut s, tap| {
        let peer_tx = peer_tx.clone();
        async move {
            let ports = (
                s.peer_addr().unwrap().port(),
                s.local_addr().unwrap().port(),
            );
            peer_tx.send(ports).unwrap();
            initial_v1_sync(&mut s, &tap).await;
            hold_open().await;
        }
    })
    .await;
    let (handle, _join) = RtrClient::spawn_unclamped(cache.config.clone());
    let (client, server) = peer_rx.recv().await.unwrap();
    wait_for("first sync", || handle.status().serial == Some(1)).await;

    // The retransmission timer takes the same field until what the client
    // last sent is acknowledged.
    let mut timer = None;
    wait_for("the keep-alive timer", || {
        timer = kernel_timer(client, server);
        matches!(timer, Some((KEEPALIVE_TIMER, _)))
    })
    .await;
    let (_, due) = timer.unwrap();
    assert!(due <= Duration::from_secs(60), "first probe due in {due:?}");
    assert!(due > Duration::from_secs(30), "first probe due in {due:?}");
}

/// `tr` in /proc/net/tcp for the keep-alive timer of an established
/// connection.
#[cfg(target_os = "linux")]
const KEEPALIVE_TIMER: u8 = 2;

/// The active timer of the loopback connection from `local` to `remote`, and
/// how long until it fires: the `tr:tm->when` column of /proc/net/tcp, in
/// hexadecimal, the time in clock ticks of 1/100 s (`USER_HZ`).
#[cfg(target_os = "linux")]
fn kernel_timer(local: u16, remote: u16) -> Option<(u8, Duration)> {
    let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let port = |at: usize| u16::from_str_radix(fields[at].split_once(':')?.1, 16).ok();
        if (port(1), port(2)) != (Some(local), Some(remote)) {
            return None;
        }
        let (kind, when) = fields[5].split_once(':')?;
        Some((
            u8::from_str_radix(kind, 16).ok()?,
            Duration::from_millis(10 * u64::from_str_radix(when, 16).ok()?),
        ))
    })
}
