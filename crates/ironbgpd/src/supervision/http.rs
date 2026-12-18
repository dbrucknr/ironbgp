//! `/livez` and `/readyz` over plain HTTP, on a listener of their own, and the
//! small HTTP server behind them, which also serves `/metrics`
//! (`crate::metrics`).
//!
//! Independent of the management API and its authentication: it is read-only,
//! reveals only the [`Report`](super::health::Report), and binds loopback
//! unless configured otherwise. `GET` and `HEAD` are all it serves, one
//! request per connection.
//!
//! Anyone who can reach such a listener can open connections to it, so each
//! listener serves at most [`MAX_CONNECTIONS`] at once and gives each a
//! deadline: a flood cannot take the descriptors BGP needs (#624, ADR-096).

use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

use super::{health::Health, log_limit::LogLimit};

/// Connections one listener serves at once; more are closed.
pub(crate) const MAX_CONNECTIONS: usize = 16;
/// Time allowed for a whole health request and its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest request head read.
const MAX_REQUEST: usize = 4096;
/// Pause after a failed `accept`, so a persistent error does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Serves health requests on `listener`. Never returns.
pub(crate) async fn serve(listener: TcpListener, health: Health) {
    serve_get(listener, "health", REQUEST_TIMEOUT, move |path| {
        respond(path, &health)
    })
    .await;
}

/// An answer to a `GET`.
pub(crate) struct Response {
    pub(crate) status: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) body: String,
}

/// Serves `GET` and `HEAD` on `listener` with what `answer` makes of the
/// request's path, allowing `timeout` for each connection. `name` is the
/// listener's in the log and in `ironbgpd_http_connections_refused_total`.
/// Never returns.
pub(crate) async fn serve_get<F>(
    listener: TcpListener,
    name: &'static str,
    timeout: Duration,
    answer: F,
) where
    F: Fn(&str) -> Response + Clone + Send + Sync + 'static,
{
    let refused = metrics::counter!("ironbgpd_http_connections_refused_total", "listener" => name);
    refused.increment(0);
    let (refusals, errors) = (LogLimit::default(), LogLimit::default());
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                    drop(stream);
                    refused.increment(1);
                    if let Some(refused) = refusals.event() {
                        tracing::warn!(
                            listener = name,
                            refused,
                            max_connections = MAX_CONNECTIONS,
                            "HTTP connections refused: too many are open"
                        );
                    }
                    continue;
                };
                let answer = answer.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    // A client that is slow or gone is its own problem.
                    let _ = tokio::time::timeout(timeout, exchange(stream, answer)).await;
                });
            }
            Err(e) => {
                if let Some(errors) = errors.event() {
                    tracing::warn!(listener = name, error = %e, errors, "HTTP listener accept error");
                }
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

async fn exchange(mut stream: TcpStream, answer: impl Fn(&str) -> Response) -> std::io::Result<()> {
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
        .write_all(response(&request, answer).as_bytes())
        .await?;
    stream.shutdown().await
}

fn response(request: &[u8], answer: impl Fn(&str) -> Response) -> String {
    let line = request.split(|&b| b == b'\r').next().unwrap_or_default();
    let line = std::str::from_utf8(line).unwrap_or_default();
    let mut words = line.split(' ');
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let path = path.split('?').next().unwrap_or_default();

    if !matches!(method, "GET" | "HEAD") {
        return render(&json("405 Method Not Allowed", String::new()));
    }
    let answer = answer(path);
    let mut response = render(&answer);
    if method == "HEAD" {
        response.truncate(response.len() - answer.body.len());
    }
    response
}

fn respond(path: &str, health: &Health) -> Response {
    let report = health.report();
    let ok = match path {
        "/livez" => report.live,
        "/readyz" => report.ready,
        _ => return json("404 Not Found", String::new()),
    };
    let status = if ok {
        "200 OK"
    } else {
        "503 Service Unavailable"
    };
    // A struct of strings and booleans always serializes.
    json(status, serde_json::to_string(&report).unwrap_or_default())
}

fn json(status: &'static str, body: String) -> Response {
    Response {
        status,
        content_type: "application/json",
        body,
    }
}

fn render(response: &Response) -> String {
    let Response {
        status,
        content_type,
        body,
    } = response;
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::supervision::health::{Condition, ListenerFamily};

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
        health.degrade(Condition::MetricsExporterDown, "bind failed");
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
