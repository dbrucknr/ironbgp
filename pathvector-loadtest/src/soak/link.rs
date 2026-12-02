//! A TCP relay between the controller and the management API that can lose
//! what passes through it, which is how ambiguous RPC outcomes are made: a
//! request the daemon applied whose reply never came, and one that never
//! arrived. It relays bytes, so it carries TLS as well as plaintext.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
};

use super::controller::ManagementEndpoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    None,
    /// Nothing from the client reaches the server.
    LoseRequests,
    /// The server gets and acts on requests; nothing comes back.
    LoseReplies,
}

pub struct ManagementLink {
    pub endpoint: ManagementEndpoint,
    fault: Arc<AtomicU8>,
    cut: watch::Sender<u64>,
    accept: JoinHandle<()>,
}

impl Drop for ManagementLink {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Copies one direction, discarding while the fault is `lost`.
async fn relay(
    mut from: impl AsyncReadExt + Unpin,
    mut to: impl AsyncWriteExt + Unpin,
    fault: Arc<AtomicU8>,
    lost: Fault,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let Ok(n @ 1..) = from.read(&mut buf).await else {
            return;
        };
        if fault.load(Ordering::SeqCst) != lost as u8 && to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

async fn serve(
    client: TcpStream,
    upstream: u16,
    fault: Arc<AtomicU8>,
    mut cut: watch::Receiver<u64>,
) {
    let Ok(server) = TcpStream::connect(("127.0.0.1", upstream)).await else {
        return;
    };
    let (client_rd, client_wr) = client.into_split();
    let (server_rd, server_wr) = server.into_split();
    // Whichever ends first drops both sockets.
    tokio::select! {
        () = relay(client_rd, server_wr, Arc::clone(&fault), Fault::LoseRequests) => {}
        () = relay(server_rd, client_wr, fault, Fault::LoseReplies) => {}
        _ = cut.changed() => {}
    }
}

impl ManagementLink {
    /// Listens on a free loopback port and relays to `upstream`.
    ///
    /// # Errors
    ///
    /// If no port can be bound.
    pub async fn start(upstream: ManagementEndpoint) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = ManagementEndpoint {
            grpc_port: listener.local_addr()?.port(),
        };
        let fault = Arc::new(AtomicU8::new(Fault::None as u8));
        let (cut, cuts) = watch::channel(0);
        let shared = Arc::clone(&fault);
        let accept = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let mut cuts = cuts.clone();
                cuts.mark_unchanged();
                connections.spawn(serve(client, upstream.grpc_port, Arc::clone(&shared), cuts));
            }
        });
        Ok(Self {
            endpoint,
            fault,
            cut,
            accept,
        })
    }

    pub fn set(&self, fault: Fault) {
        self.fault.store(fault as u8, Ordering::SeqCst);
    }

    /// Drops every connection, and restores the link for new ones.
    pub fn cut(&self) {
        self.set(Fault::None);
        self.cut.send_modify(|n| *n += 1);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{sync::mpsc, time::timeout};

    use super::*;

    /// A server that reports what it receives and answers each read.
    async fn server() -> (ManagementEndpoint, mpsc::UnboundedReceiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = ManagementEndpoint {
            grpc_port: listener.local_addr().unwrap().port(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n @ 1..) = s.read(&mut buf).await {
                        tx.send(buf[..n].to_vec()).unwrap();
                        s.write_all(b"ok").await.unwrap();
                    }
                });
            }
        });
        (endpoint, rx)
    }

    async fn reply(s: &mut TcpStream) -> Option<usize> {
        let mut buf = [0u8; 2];
        timeout(Duration::from_millis(500), s.read(&mut buf))
            .await
            .ok()
            .and_then(Result::ok)
    }

    #[tokio::test]
    async fn requests_or_replies_are_lost_as_asked_and_a_cut_ends_the_connection() {
        let (upstream, mut received) = server().await;
        let link = ManagementLink::start(upstream).await.unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", link.endpoint.grpc_port))
            .await
            .unwrap();
        s.write_all(b"one").await.unwrap();
        assert_eq!(received.recv().await.unwrap(), b"one");
        assert_eq!(reply(&mut s).await, Some(2));

        link.set(Fault::LoseReplies);
        s.write_all(b"two").await.unwrap();
        assert_eq!(received.recv().await.unwrap(), b"two", "applied");
        assert_eq!(reply(&mut s).await, None, "and never acknowledged");

        link.set(Fault::LoseRequests);
        s.write_all(b"three").await.unwrap();
        let arrived = timeout(Duration::from_millis(500), received.recv()).await;
        assert!(arrived.is_err(), "{arrived:?}");

        link.cut();
        assert_eq!(reply(&mut s).await, Some(0), "closed");
        let mut again = TcpStream::connect(("127.0.0.1", link.endpoint.grpc_port))
            .await
            .unwrap();
        again.write_all(b"four").await.unwrap();
        assert_eq!(received.recv().await.unwrap(), b"four");
    }
}
