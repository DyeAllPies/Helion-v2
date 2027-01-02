//! In-memory pub/sub event bus, mirroring Go's `internal/events/bus.go`.
//!
//! Decouples event producers (job transitions, node lifecycle) from
//! consumers (WebSocket streams, future webhooks). Events are ephemeral —
//! the audit log remains the durable record.
//!
//! Concurrency: `publish` is non-blocking. If a subscriber's channel is
//! full, the event is dropped and a warning is logged.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::mpsc;

use crate::topics::matches_any;

const DEFAULT_BUFFER_SIZE: usize = 256;

/// A single event published on the bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    #[serde(rename = "type")]
    pub topic: String,
    #[serde(with = "time::serde::rfc3339")]
    pub timestamp: OffsetDateTime,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

impl Event {
    /// Creates an event with a generated ID and the current timestamp.
    pub fn new(topic: impl Into<String>, data: Value) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            topic: topic.into(),
            timestamp: OffsetDateTime::now_utc(),
            data,
        }
    }
}

struct Subscriber {
    tx: mpsc::Sender<Event>,
    topics: Vec<String>,
}

struct Inner {
    subs: RwLock<HashMap<u64, Subscriber>>,
    next_id: AtomicU64,
    buffer_size: usize,
}

/// An in-memory pub/sub event bus. Cheap to clone — internally an `Arc`.
#[derive(Clone)]
pub struct EventBus(Arc<Inner>);

impl EventBus {
    /// Creates a new bus. `buffer_size` controls the channel buffer per
    /// subscriber; `0` falls back to 256.
    pub fn new(buffer_size: usize) -> Self {
        Self(Arc::new(Inner {
            subs: RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            buffer_size: if buffer_size == 0 {
                DEFAULT_BUFFER_SIZE
            } else {
                buffer_size
            },
        }))
    }

    /// Sends `event` to every subscriber whose topic patterns match.
    /// Non-blocking: a full subscriber channel drops the event.
    pub fn publish(&self, event: Event) {
        let subs = self.0.subs.read().expect("event bus subs lock poisoned");
        for sub in subs.values() {
            if matches_any(&event.topic, &sub.topics) && sub.tx.try_send(event.clone()).is_err() {
                tracing::warn!(event_type = %event.topic, "event bus: subscriber channel full, dropping event");
            }
        }
    }

    /// Registers a subscriber for the given topic patterns (supports the
    /// trailing-wildcard glob from [`crate::topics::matches`]). Dropping
    /// the returned [`Subscription`] unsubscribes automatically.
    pub fn subscribe<I, S>(&self, topics: I) -> Subscription
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let (tx, rx) = mpsc::channel(self.0.buffer_size);
        let topics = topics.into_iter().map(Into::into).collect();

        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        self.0
            .subs
            .write()
            .expect("event bus subs lock poisoned")
            .insert(id, Subscriber { tx, topics });

        Subscription {
            id,
            rx,
            bus: Arc::downgrade(&self.0),
        }
    }

    /// Number of subscriptions ever made on this bus, ended ones included.
    /// Unlike [`EventBus::subscriber_count`] it never goes down, so it also
    /// shows a subscription that was dropped at once.
    pub fn subscriptions_made(&self) -> u64 {
        self.0.next_id.load(Ordering::Relaxed)
    }

    /// Number of active subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.0
            .subs
            .read()
            .expect("event bus subs lock poisoned")
            .len()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_BUFFER_SIZE)
    }
}

/// A live subscription. Receive events via [`Subscription::recv`];
/// dropping this unsubscribes from the bus (no manual `Cancel()` needed,
/// unlike the Go original).
pub struct Subscription {
    id: u64,
    rx: mpsc::Receiver<Event>,
    bus: Weak<Inner>,
}

impl Subscription {
    /// Awaits the next event, or `None` once the bus has been dropped.
    pub async fn recv(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(inner) = self.bus.upgrade() {
            inner
                .subs
                .write()
                .expect("event bus subs lock poisoned")
                .remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn delivers_to_matching_subscriber() {
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe(["job.*"]);

        bus.publish(Event::new("job.completed", json!({"job_id": "1"})));

        let event = sub.recv().await.expect("expected an event");
        assert_eq!(event.topic, "job.completed");
    }

    #[test]
    fn subscriptions_made_survives_a_drop() {
        let bus = EventBus::new(0);
        assert_eq!(bus.subscriptions_made(), 0);

        drop(bus.subscribe(["job.*"]));

        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.subscriptions_made(), 1);
    }

    #[tokio::test]
    async fn skips_non_matching_subscriber() {
        let bus = EventBus::new(0);
        let mut job_sub = bus.subscribe(["job.*"]);
        let mut node_sub = bus.subscribe(["node.*"]);

        bus.publish(Event::new("job.completed", json!({})));

        assert!(job_sub.recv().await.is_some());
        assert!(node_sub.try_recv_is_empty());
    }

    impl Subscription {
        fn try_recv_is_empty(&mut self) -> bool {
            self.rx.try_recv().is_err()
        }
    }

    #[tokio::test]
    async fn star_subscribes_to_everything() {
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe(["*"]);

        bus.publish(Event::new("anything.at.all", json!({})));

        assert!(sub.recv().await.is_some());
    }

    #[tokio::test]
    async fn multiple_exact_topics() {
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe(["job.completed", "job.failed"]);

        bus.publish(Event::new("job.completed", json!({})));
        bus.publish(Event::new("job.retrying", json!({})));
        bus.publish(Event::new("job.failed", json!({})));

        assert_eq!(sub.recv().await.unwrap().topic, "job.completed");
        assert_eq!(sub.recv().await.unwrap().topic, "job.failed");
    }

    #[tokio::test]
    async fn dropping_subscription_unsubscribes() {
        let bus = EventBus::new(0);
        let sub = bus.subscribe(["*"]);
        assert_eq!(bus.subscriber_count(), 1);

        drop(sub);
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn full_channel_drops_event_without_blocking() {
        let bus = EventBus::new(1);
        let mut sub = bus.subscribe(["*"]);

        bus.publish(Event::new("job.completed", json!({"n": 1})));
        bus.publish(Event::new("job.completed", json!({"n": 2}))); // dropped, channel full

        let event = sub.recv().await.unwrap();
        assert_eq!(event.data["n"], 1);
    }
}
