//! A cached socket has one reader. The idle reader yields ownership to a
//! queued submission before it can consume any of that submission's frames.
use super::{Key, Link, Message, Mutex, OwnedMutexGuard, Socket};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub(super) const TTL: Duration = Duration::from_secs(3600);
pub(super) const READ_BUFFER: usize = 16 * 1024;
const MAX_SOCKETS: usize = 64;
const MAX_BYTES: usize = 32 * 1024 * 1024;
type Entries = HashMap<Key, (Link, Instant)>;
pub(super) type Cache = Arc<std::sync::Mutex<Entries>>;

pub(in crate::upstream) struct Session {
    pub(super) socket: Arc<Mutex<Option<Socket>>>,
    wake: watch::Sender<()>,
    high_water: AtomicUsize,
}

impl Session {
    pub(super) fn new() -> (Link, watch::Receiver<()>) {
        let (wake, rx) = watch::channel(());
        (
            Arc::new(Self {
                socket: Arc::new(Mutex::new(None)),
                wake,
                high_water: AtomicUsize::new(0),
            }),
            rx,
        )
    }

    pub(super) async fn claim(&self) -> OwnedMutexGuard<Option<Socket>> {
        let lock = self.socket.clone().lock_owned();
        tokio::pin!(lock);
        // Enqueue first: Tokio's FIFO mutex prevents the watcher reacquiring
        // ahead of a sender, even when several branches arrive together.
        if let std::task::Poll::Ready(guard) = futures_util::poll!(&mut lock) {
            return guard;
        }
        self.wake.send_replace(());
        lock.await
    }

    pub(super) fn charge(&self, bytes: usize) {
        self.high_water.fetch_max(bytes, Ordering::Relaxed);
    }

    pub(super) fn closed(&self) -> bool {
        self.wake.is_closed()
    }

    pub(super) fn monitor(&self, cache: &Cache, rx: watch::Receiver<()>) {
        // Do not keep the session or the cache alive. Dropping the last
        // cached/active reference closes the channel and releases the reader.
        let slot = self.socket.clone();
        let cache = Arc::downgrade(cache);
        tokio::spawn(async move {
            watch_socket(&slot, rx).await;
            remove_aliases(cache, &slot);
        });
    }
}

fn remove_aliases(cache: Weak<std::sync::Mutex<Entries>>, slot: &Arc<Mutex<Option<Socket>>>) {
    if let Some(cache) = cache.upgrade() {
        cache
            .lock()
            .unwrap()
            .retain(|_, (link, _)| !Arc::ptr_eq(&link.socket, slot));
    }
}

async fn watch_socket<S>(slot: &Mutex<Option<Socket<S>>>, mut wake: watch::Receiver<()>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let mut guard = slot.lock().await;
        let Some(socket) = guard.as_mut() else { return };
        let deadline = tokio::time::sleep(TTL);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                request = wake.changed() => {
                    if request.is_err() { break; }
                    // Drop the guard and queue behind the waiting submission.
                    break;
                }
                _ = &mut deadline => { *guard = None; return; }
                frame = socket.stream.next() => match frame {
                    Some(Ok(Message::Ping(_))) => {
                        // Tungstenite queues Pong on read. Flush it even if
                        // there is never another model submission.
                        if !matches!(tokio::time::timeout(Duration::from_secs(2), socket.stream.flush()).await, Ok(Ok(()))) {
                            *guard = None;
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(_) | Message::Binary(_))) if socket.trailers < 32 => {
                        socket.trailers += 1;
                    }
                    _ => {
                        *guard = None;
                        return;
                    }
                }
            }
        }
        if wake.has_changed().is_err() {
            *guard = None;
            return;
        }
    }
}

// Response IDs can alias a single live socket. Charge its buffers once,
// evict all aliases together, and never close a transfer's own Arc.
pub(super) fn trim(entries: &mut Entries, newest: &Link) {
    let mut sockets = HashMap::new();
    for (link, at) in entries.values() {
        let bytes = READ_BUFFER + link.high_water.load(Ordering::Relaxed);
        let latest = sockets.entry(Arc::as_ptr(link)).or_insert((*at, bytes));
        latest.0 = latest.0.max(*at);
    }
    let mut bytes: usize = sockets.values().map(|v| v.1).sum();
    if sockets.len() <= MAX_SOCKETS && bytes <= MAX_BYTES {
        return;
    }
    let mut oldest: Vec<_> = sockets
        .iter()
        .filter(|(ptr, _)| **ptr != Arc::as_ptr(newest))
        .map(|(&ptr, &(at, size))| (at, ptr, size))
        .collect();
    oldest.sort_unstable_by_key(|v| v.0);
    // Always allow one oversized conversation to continue on its own.
    for (_, ptr, size) in oldest {
        if bytes <= MAX_BYTES && sockets.len() <= MAX_SOCKETS {
            break;
        }
        sockets.remove(&ptr);
        bytes -= size;
    }
    entries.retain(|_, (link, _)| sockets.contains_key(&Arc::as_ptr(link)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
    use uuid::Uuid;

    fn key(id: usize) -> Key {
        (
            Uuid::nil(),
            Uuid::nil(),
            Uuid::nil(),
            "fixture".into(),
            id.to_string(),
        )
    }

    #[test]
    fn cache_budgets_count_unique_connections_and_remove_all_aliases() {
        let mut entries = Entries::new();
        let (first, _rx) = Session::new();
        let (second, _rx2) = Session::new();
        first.charge(MAX_BYTES / 2);
        for i in 0..80 {
            entries.insert(key(i), (first.clone(), Instant::now()));
        }
        entries.insert(key(80), (second.clone(), Instant::now()));
        trim(&mut entries, &second);
        assert_eq!(entries.len(), 81);
        second.charge(MAX_BYTES / 2);
        trim(&mut entries, &second);
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(&key(80)));
        for i in 81..=80 + MAX_SOCKETS {
            let (link, _rx) = Session::new();
            entries.insert(key(i), (link.clone(), Instant::now()));
            trim(&mut entries, &link);
        }
        assert_eq!(entries.len(), MAX_SOCKETS);
        assert!(!entries.contains_key(&key(80)));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_ping_disconnect_and_expiry_release_the_reader() {
        for cause in ["eof", "expiry", "retire"] {
            let (client, peer) = tokio::io::duplex(1024);
            let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
            let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let socket = Mutex::new(Some(Socket::new(client)));
            let (wake, rx) = watch::channel(());
            let idle = watch_socket(&socket, rx);
            let peer = async {
                let ping = bytes::Bytes::from_static(b"idle");
                server.send(Message::Ping(ping.clone())).await.unwrap();
                assert_eq!(server.next().await.unwrap().unwrap(), Message::Pong(ping));
                match cause {
                    "eof" => drop(server),
                    "expiry" => tokio::time::advance(TTL).await,
                    _ => drop(wake),
                }
            };
            tokio::join!(idle, peer);
            assert!(socket.lock().await.is_none());
        }
    }
}
