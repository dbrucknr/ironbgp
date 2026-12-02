//! A mock RTR cache (RFC 8210 v1) whose VRP set the workload changes at will.
//!
//! On each change it sends Serial Notify (§5.2); the router then asks with a
//! Serial Query (§5.3) and gets the difference, or Cache Reset (§5.9) if the
//! serial it names is no longer held. PDUs are encoded here by hand, apart
//! from `pathvector-rpki`'s encoder.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, tcp::OwnedWriteHalf},
    sync::watch,
    task::{JoinHandle, JoinSet},
};

use super::wire::Prefix;

const VERSION: u8 = 1;
const SESSION_ID: u16 = 0x0236;
const SERIAL_NOTIFY: u8 = 0;
const SERIAL_QUERY: u8 = 1;
const RESET_QUERY: u8 = 2;
const CACHE_RESPONSE: u8 = 3;
const IPV4_PREFIX: u8 = 4;
const END_OF_DATA: u8 = 7;
const CACHE_RESET: u8 = 8;
const HEADER_LEN: usize = 8;
/// Serials kept for incremental answers.
const HISTORY: usize = 64;

/// A Validated ROA Payload with `max_len` equal to the prefix length unless
/// said otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Vrp {
    pub prefix: Prefix,
    pub max_len: u8,
    pub asn: u32,
}

struct Cache {
    serial: u32,
    history: BTreeMap<u32, BTreeSet<Vrp>>,
}

impl Cache {
    fn current(&self) -> &BTreeSet<Vrp> {
        &self.history[&self.serial]
    }
}

pub struct MockRtr {
    pub addr: SocketAddr,
    cache: Arc<Mutex<Cache>>,
    notify: watch::Sender<u32>,
    accept: JoinHandle<()>,
}

impl Drop for MockRtr {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

fn pdu(kind: u8, field: u16, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(HEADER_LEN + payload.len()).expect("short PDU");
    let mut out = vec![VERSION, kind];
    out.extend_from_slice(&field.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// §5.6: flags (1 = announce), length, max length, zero, prefix, ASN.
fn prefix_pdu(vrp: Vrp, announce: bool) -> Vec<u8> {
    let mut payload = vec![u8::from(announce), vrp.prefix.len, vrp.max_len, 0];
    payload.extend_from_slice(&Ipv4Addr::from(vrp.prefix.addr).octets());
    payload.extend_from_slice(&vrp.asn.to_be_bytes());
    pdu(IPV4_PREFIX, 0, &payload)
}

/// §5.8, with Refresh / Retry / Expire inside the §6 ranges. Retry is short
/// so a restarted daemon or dropped connection is not left waiting.
fn end_of_data(serial: u32) -> Vec<u8> {
    let mut payload = serial.to_be_bytes().to_vec();
    for interval in [3600u32, 1, 7200] {
        payload.extend_from_slice(&interval.to_be_bytes());
    }
    pdu(END_OF_DATA, SESSION_ID, &payload)
}

/// The answer to a Reset Query (`since` is `None`) or a Serial Query.
fn answer(cache: &Cache, since: Option<u32>) -> Vec<u8> {
    let empty = BTreeSet::new();
    let old = match since {
        None => &empty,
        Some(serial) => match cache.history.get(&serial) {
            Some(set) => set,
            None => return pdu(CACHE_RESET, 0, &[]),
        },
    };
    let now = cache.current();
    let mut out = pdu(CACHE_RESPONSE, SESSION_ID, &[]);
    for &vrp in old.difference(now) {
        out.extend(prefix_pdu(vrp, false));
    }
    for &vrp in now.difference(old) {
        out.extend(prefix_pdu(vrp, true));
    }
    out.extend(end_of_data(cache.serial));
    out
}

async fn serve(stream: TcpStream, cache: Arc<Mutex<Cache>>, mut changed: watch::Receiver<u32>) {
    let (mut rd, mut wr) = stream.into_split();
    let (queries_tx, mut queries) = tokio::sync::mpsc::channel(4);
    // A separate reader, since reading a PDU cannot be cancelled mid-way.
    let mut reader = JoinSet::new();
    reader.spawn(async move {
        loop {
            let mut header = [0u8; HEADER_LEN];
            if rd.read_exact(&mut header).await.is_err() {
                return;
            }
            let since = match header[1] {
                RESET_QUERY => None,
                SERIAL_QUERY => {
                    let mut serial = [0u8; 4];
                    if rd.read_exact(&mut serial).await.is_err() {
                        return;
                    }
                    Some(u32::from_be_bytes(serial))
                }
                // An Error Report or anything else ends the exchange.
                _ => return,
            };
            if queries_tx.send(since).await.is_err() {
                return;
            }
        }
    });
    changed.mark_unchanged();
    let send = async |wr: &mut OwnedWriteHalf, bytes: Vec<u8>| wr.write_all(&bytes).await.is_ok();
    loop {
        let bytes = tokio::select! {
            query = queries.recv() => match query {
                Some(since) => answer(&cache.lock().unwrap(), since),
                None => return,
            },
            notified = changed.changed() => {
                if notified.is_err() {
                    return;
                }
                let serial = *changed.borrow_and_update();
                pdu(SERIAL_NOTIFY, SESSION_ID, &serial.to_be_bytes())
            }
        };
        if !send(&mut wr, bytes).await {
            return;
        }
    }
}

impl MockRtr {
    /// Starts on a free loopback port with `initial` as serial 1.
    ///
    /// # Errors
    ///
    /// If no port can be bound.
    pub async fn start(initial: BTreeSet<Vrp>) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let cache = Arc::new(Mutex::new(Cache {
            serial: 1,
            history: BTreeMap::from([(1, initial)]),
        }));
        let (notify, changed) = watch::channel(1u32);
        let shared = Arc::clone(&cache);
        let accept = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                sessions.spawn(serve(stream, Arc::clone(&shared), changed.clone()));
            }
        });
        Ok(Self {
            addr,
            cache,
            notify,
            accept,
        })
    }

    /// Replaces the VRP set and notifies connected routers.
    ///
    /// # Panics
    ///
    /// If a session task panicked while holding the cache.
    pub fn set(&self, vrps: BTreeSet<Vrp>) {
        let serial = {
            let mut cache = self.cache.lock().unwrap();
            if *cache.current() == vrps {
                return;
            }
            cache.serial += 1;
            let serial = cache.serial;
            cache.history.insert(serial, vrps);
            while cache.history.len() > HISTORY {
                cache.history.pop_first();
            }
            serial
        };
        let _ = self.notify.send(serial);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pathvector_rpki::{RoaValidity, RtrClient, RtrConfig};

    use super::*;

    async fn until(mut ok: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("condition not reached");
    }

    /// The daemon's own RTR client follows this cache through an initial sync,
    /// an announcement and a withdrawal.
    #[tokio::test]
    async fn the_daemons_rtr_client_follows_changes() {
        let prefix = Prefix::new(Ipv4Addr::new(10, 5, 0, 0), 24);
        let vrp = Vrp {
            prefix,
            max_len: 24,
            asn: 65551,
        };
        let rtr = MockRtr::start(BTreeSet::new()).await.unwrap();
        let (handle, task) = RtrClient::spawn(RtrConfig {
            port: rtr.addr.port(),
            ..RtrConfig::default()
        });
        let validity = || handle.validate_v4(Ipv4Addr::new(10, 5, 0, 0), 24, 64501);
        until(|| handle.status().connected).await;
        assert_eq!(validity(), RoaValidity::NotFound);

        rtr.set(BTreeSet::from([vrp]));
        until(|| validity() == RoaValidity::Invalid).await;

        rtr.set(BTreeSet::from([vrp, Vrp { asn: 64501, ..vrp }]));
        until(|| validity() == RoaValidity::Valid).await;

        rtr.set(BTreeSet::new());
        until(|| validity() == RoaValidity::NotFound).await;
        task.abort();
    }
}
