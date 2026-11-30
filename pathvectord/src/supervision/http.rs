//! `/livez` and `/readyz` over plain HTTP, on a listener of their own.
//!
//! Independent of the management API and its authentication: it is read-only,
//! reveals only the [`Report`](super::health::Report), and binds loopback
//! unless configured otherwise. `GET` and `HEAD` are all it serves, one
//! request per connection.

use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

use super::health::Health;

/// Connections served at once; more are closed.
const MAX_CONNECTIONS: usize = 16;
/// Time allowed for a whole request and its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest request head read.
const MAX_REQUEST: usize = 4096;
/// Pause after a failed `accept`, so a persistent error does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Serves health requests on `listener`. Never returns.
pub(crate) async fn serve(listener: TcpListener, health: Health) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                    continue;
                };
                let health = health.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    // A client that is slow or gone is its own problem.
                    let _ = tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &health)).await;
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "health listener accept error");
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

async fn answer(mut stream: TcpStream, health: &Health) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0; 512];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await?;
        if read == 0 || request.len() + read > MAX_REQUEST {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..read]);
    }
    stream
        .write_all(response(&request, health).as_bytes())
        .await?;
    stream.shutdown().await
}

fn response(request: &[u8], health: &Health) -> String {
    let line = request.split(|&b| b == b'\r').next().unwrap_or_default();
    let line = std::str::from_utf8(line).unwrap_or_default();
    let mut words = line.split(' ');
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let path = path.split('?').next().unwrap_or_default();

    if !matches!(method, "GET" | "HEAD") {
        return render("405 Method Not Allowed", "");
    }
    let report = health.report();
    let ok = match path {
        "/livez" => report.live,
        "/readyz" => report.ready,
        _ => return render("404 Not Found", ""),
    };
    let status = if ok {
        "200 OK"
    } else {
        "503 Service Unavailable"
    };
    // A struct of strings and booleans always serializes.
    let body = serde_json::to_string(&report).unwrap_or_default();
    let mut response = render(status, &body);
    if method == "HEAD" {
        response.truncate(response.len() - body.len());
    }
    response
}

fn render(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::supervision::health::{Degradation, ListenerFamily};

    async fn start(health: Health) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, health));
        addr
    }

    async fn exchange(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    async fn get(addr: SocketAddr, path: &str) -> String {
        exchange(
            addr,
            &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await
    }

    fn ready() -> Health {
        let health = Health::new();
        health.listener_bound(ListenerFamily::Ipv4);
        health.heartbeat().beat();
        health.startup_complete();
        health
    }

    #[tokio::test]
    async fn liveness_and_readiness_differ_during_startup() {
        let addr = start(Health::new()).await;
        assert!(get(addr, "/livez").await.starts_with("HTTP/1.1 200 "));
        let readyz = get(addr, "/readyz").await;
        assert!(readyz.starts_with("HTTP/1.1 503 "), "{readyz}");
        assert!(readyz.contains(r#""reason":"starting""#), "{readyz}");
    }

    #[tokio::test]
    async fn a_degraded_daemon_is_ready_and_says_why() {
        let health = ready();
        health.degrade(Degradation::MetricsExporterDown, "bind failed");
        let addr = start(health).await;
        let readyz = get(addr, "/readyz?verbose").await;
        assert!(readyz.starts_with("HTTP/1.1 200 "), "{readyz}");
        assert!(readyz.contains(r#""reason":"metrics_exporter_down""#));
    }

    #[tokio::test]
    async fn a_failed_daemon_is_not_live() {
        let health = ready();
        health.fail("fib_writer_stopped", "panicked");
        let addr = start(health).await;
        assert!(get(addr, "/livez").await.starts_with("HTTP/1.1 503 "));
    }

    #[tokio::test]
    async fn only_the_health_paths_and_read_methods_are_served() {
        let addr = start(ready()).await;
        assert!(get(addr, "/metrics").await.starts_with("HTTP/1.1 404 "));
        let post = exchange(addr, "POST /readyz HTTP/1.1\r\n\r\n").await;
        assert!(post.starts_with("HTTP/1.1 405 "), "{post}");
        let head = exchange(addr, "HEAD /readyz HTTP/1.1\r\n\r\n").await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "HEAD has no body: {head}");
    }

    #[tokio::test]
    async fn an_oversized_request_is_closed_without_an_answer() {
        let addr = start(ready()).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        // The server may close while this is still being written.
        let _ = stream.write_all(&[b'a'; MAX_REQUEST + 1024]).await;
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        assert!(response.is_empty());
        assert!(get(addr, "/livez").await.starts_with("HTTP/1.1 200 "));
    }
}
