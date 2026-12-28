//! The shared RPC reader must never wait for a slow client. Only active
//! subscribers allocate backlog space, and each has its own loss counter.
use super::item_ids::{InjectionStamps, ItemId, MAX_IDS};
use super::observation::{Observation, Projection};
use crate::error::Error;
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{
    broadcast::error::{RecvError, TryRecvError},
    mpsc,
};

pub(super) const MAX_EVENTS: usize = 8192;
const MAX_BYTES: usize = 32 * 1024 * 1024;
// Stdio can carry individual media items larger than the backlog budget.
// Allow a short sequence of those items and their completion notifications.
const MIN_EVENTS: usize = 8;

#[derive(Default)]
struct Backlog {
    parked: Weak<tokio::sync::Notify>,
    // Opt-in, thread-local and separate from the event queue. Synthetic
    // injection echoes never wake a receiver or displace real notifications.
    injected_ids: Option<Vec<ItemId>>,
    injection_stamps: Option<InjectionStamps>,
    injection_observations: Option<(Projection, Vec<Observation>)>,
    entries: VecDeque<(Arc<Value>, usize)>,
    bytes: usize,
    lost: u64,
}

struct Subscriber {
    backlog: Weak<Mutex<Backlog>>,
    ready: mpsc::Sender<()>,
    capacity: usize,
}

type Subscribers = Mutex<Vec<Subscriber>>;

#[derive(Clone, Default)]
pub(crate) struct Sender(Arc<Subscribers>);

pub(crate) struct Receiver {
    subscribers: Weak<Subscribers>,
    backlog: Arc<Mutex<Backlog>>,
    ready: mpsc::Receiver<()>,
}

impl Sender {
    pub(super) fn injected_item(&self, item: &Value, turn: &str) {
        let subscribers: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.backlog.upgrade())
            .collect();
        for queue in subscribers {
            let mut backlog = queue.lock().unwrap();
            if matches!(item["type"].as_str(), Some("message" | "compaction")) {
                if let Some(stamps) = &mut backlog.injection_stamps {
                    stamps.observe(item, turn);
                }
            } else if let Some(ids) = &mut backlog.injected_ids
                && ids.len() < MAX_IDS
                && let Some(id) = ItemId::read(item)
            {
                ids.push(id);
            }
            if let Some((projection, seen)) = &backlog.injection_observations
                && seen.len() < MAX_IDS
            {
                let projection = *projection;
                drop(backlog);
                if let Some(observation) = Observation::from_rpc(item, projection)
                    && let Some((_, seen)) = &mut queue.lock().unwrap().injection_observations
                    && seen.len() < MAX_IDS
                {
                    seen.push(observation);
                }
            }
        }
    }

    pub(super) fn subscribe(&self) -> Receiver {
        Receiver::new(Arc::downgrade(&self.0), MAX_EVENTS)
    }

    pub(super) fn publish(&self, event: &Arc<Value>, bytes: usize) -> bool {
        let mut subscribers = self.0.lock().unwrap();
        subscribers.retain(|subscriber| {
            let Some(backlog) = subscriber.backlog.upgrade() else {
                return false;
            };
            let mut queue = backlog.lock().unwrap();
            let wake = queue.entries.is_empty();
            // Keep the newest events for cleanup, including turn/completed.
            // The reader observes loss before any later event.
            while queue.entries.len() >= subscriber.capacity
                || (queue.entries.len() >= MIN_EVENTS
                    && queue.bytes.saturating_add(bytes) > MAX_BYTES)
            {
                let (_, size) = queue.entries.pop_front().unwrap();
                queue.bytes -= size;
                queue.lost += 1;
            }
            queue.entries.push_back((event.clone(), bytes));
            if wake && let Some(parked) = queue.parked.upgrade() {
                parked.notify_one();
            }
            queue.bytes += bytes;
            drop(queue);
            if wake {
                // A full signal channel already guarantees a wakeup.
                let _ = subscriber.ready.try_send(());
            }
            true
        });
        !subscribers.is_empty()
    }
}

impl Receiver {
    // The turn guard must keep its original receiver (including terminal
    // evidence). Signal the parked owner without creating a second backlog.
    pub(crate) fn wake_parked(&self, signal: &Arc<tokio::sync::Notify>) {
        let mut queue = self.backlog.lock().unwrap();
        queue.parked = Arc::downgrade(signal);
        if !queue.entries.is_empty() || queue.lost != 0 {
            signal.notify_one();
        }
    }

    pub(crate) fn capture_injected_ids(&mut self) {
        self.backlog.lock().unwrap().injected_ids = Some(Vec::new());
    }

    pub(crate) fn capture_injection_observations(&mut self, projection: Projection) {
        self.backlog.lock().unwrap().injection_observations = Some((projection, Vec::new()));
    }

    pub(crate) fn take_injection_observations(&mut self) -> Option<Vec<Observation>> {
        self.backlog
            .lock()
            .unwrap()
            .injection_observations
            .take()
            .map(|(_, seen)| seen)
    }

    pub(crate) fn capture_injection_stamps(&mut self, stamps: InjectionStamps) {
        self.backlog.lock().unwrap().injection_stamps = Some(stamps);
    }

    pub(crate) fn take_injection_stamps(&mut self) -> Option<InjectionStamps> {
        self.backlog.lock().unwrap().injection_stamps.take()
    }

    pub(crate) fn take_injected_ids(&mut self) -> Vec<ItemId> {
        self.backlog
            .lock()
            .unwrap()
            .injected_ids
            .take()
            .unwrap_or_default()
    }

    fn new(subscribers: Weak<Subscribers>, capacity: usize) -> Self {
        let backlog = Arc::new(Mutex::new(Backlog::default()));
        let (signal, ready) = mpsc::channel(1);
        if let Some(list) = subscribers.upgrade() {
            let mut list = list.lock().unwrap();
            list.retain(|s| !s.ready.is_closed());
            list.push(Subscriber {
                backlog: Arc::downgrade(&backlog),
                ready: signal,
                capacity,
            });
        }
        Self {
            subscribers,
            backlog,
            ready,
        }
    }

    pub(crate) fn resubscribe(&self) -> Self {
        Self::new(self.subscribers.clone(), MAX_EVENTS)
    }

    pub(crate) fn try_recv(&mut self) -> Result<Value, TryRecvError> {
        let mut queue = self.backlog.lock().unwrap();
        if queue.lost != 0 {
            return Err(TryRecvError::Lagged(std::mem::take(&mut queue.lost)));
        }
        if let Some((event, bytes)) = queue.entries.pop_front() {
            queue.bytes -= bytes;
            drop(queue);
            return Ok(Arc::unwrap_or_clone(event));
        }
        if self.ready.is_closed() {
            return Err(TryRecvError::Closed);
        }
        Err(TryRecvError::Empty)
    }

    pub(crate) async fn recv(&mut self) -> Result<Value, RecvError> {
        tokio::task::consume_budget().await;
        loop {
            match self.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Lagged(count)) => return Err(RecvError::Lagged(count)),
                Err(TryRecvError::Closed) => return Err(RecvError::Closed),
                Err(TryRecvError::Empty) => {
                    self.ready.recv().await;
                }
            }
        }
    }
}

pub(crate) fn stream_error(error: RecvError) -> Error {
    match error {
        RecvError::Lagged(count) => Error::new(
            "STREAM_BACKPRESSURE",
            &format!("原生事件缓冲区已满，丢失 {count} 条事件。"),
        ),
        RecvError::Closed => Error::new("STREAM_EVENTS_LOST", "原生事件通道已关闭。"),
    }
}

#[cfg(test)]
pub(crate) fn channel(capacity: usize) -> (Sender, Receiver) {
    let sender = Sender::default();
    let receiver = Receiver::new(Arc::downgrade(&sender.0), capacity);
    (sender, receiver)
}

#[cfg(test)]
impl Sender {
    pub(crate) fn send(&self, event: Value) -> Result<(), Value> {
        let bytes = crate::media::json_size(&event).unwrap();
        let event = Arc::new(event);
        self.publish(&event, bytes)
            .then_some(())
            .ok_or_else(|| Arc::unwrap_or_clone(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn parked_monitor_wakes_for_queued_and_future_events_without_consuming_them() {
        use futures_util::FutureExt;
        let (sender, mut receiver) = channel(1);
        sender.send(json!("queued")).unwrap();
        let signal = Arc::new(tokio::sync::Notify::new());
        receiver.wake_parked(&signal);
        assert!(signal.notified().now_or_never().is_some());
        assert_eq!(receiver.try_recv().unwrap(), "queued");
        assert!(signal.notified().now_or_never().is_none());
        sender.send(json!("stale")).unwrap();
        sender.send(json!("terminal")).unwrap();
        assert!(signal.notified().now_or_never().is_some());
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Lagged(1))));
        assert_eq!(receiver.try_recv().unwrap(), "terminal");
    }

    #[tokio::test]
    async fn byte_pressure_is_local_and_reports_loss_before_the_remaining_events() {
        let tx = Sender::default();
        let mut slow = tx.subscribe();
        let mut fast = tx.subscribe();
        // Account for large frames without allocating their payloads in the test.
        for index in 0..18 {
            assert!(tx.publish(&Arc::new(json!(index)), MAX_BYTES / 16));
            assert_eq!(fast.recv().await.unwrap(), index);
        }
        let error = stream_error(slow.recv().await.unwrap_err());
        assert_eq!(error.code, "STREAM_BACKPRESSURE");
        assert!(error.message.contains("丢失 2 条"));
        for index in 2..18 {
            assert_eq!(slow.recv().await.unwrap(), index);
        }
        assert_eq!(slow.backlog.lock().unwrap().bytes, 0);
        assert!(tx.publish(&Arc::new(json!("large")), MAX_BYTES + 1));
        tx.send(json!("terminal")).unwrap();
        drop(tx);
        assert_eq!(slow.recv().await.unwrap(), "large");
        assert_eq!(slow.recv().await.unwrap(), "terminal");
        assert_eq!(
            stream_error(slow.recv().await.unwrap_err()).code,
            "STREAM_EVENTS_LOST"
        );
    }

    #[tokio::test]
    async fn cancelled_wait_and_dropped_receiver_leave_no_payload_or_stale_wakeup() {
        let (tx, mut rx) = channel(2);
        for index in 0..4 {
            assert!(futures_util::poll!(std::pin::pin!(rx.recv())).is_pending());
            tx.send(json!(index)).unwrap();
            assert_eq!(rx.recv().await.unwrap(), index);
        }
        let value = Arc::new(json!("private"));
        assert!(tx.publish(&value, 9));
        assert_eq!(Arc::strong_count(&value), 2);
        drop(rx);
        assert_eq!(Arc::strong_count(&value), 1);
        assert!(!tx.publish(&value, 9));
        let mut next = tx.subscribe();
        assert_eq!(next.try_recv(), Err(TryRecvError::Empty));
        assert!(futures_util::poll!(std::pin::pin!(next.recv())).is_pending());
        drop(tx);
        assert_eq!(next.recv().await, Err(RecvError::Closed));
    }
}
