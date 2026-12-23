//! Live analytics sink: subscribes to the coordinator's event bus and
//! writes events to PostgreSQL in batches. Replaces
//! `internal/analytics/sink.go` + `sink_unified.go`.
//!
//! Design (unchanged from the Go original):
//!
//!   - Subscribes to `"*"` (every topic) on the event bus.
//!   - Buffers events in memory up to `batch_size` or `flush_interval`,
//!     whichever comes first.
//!   - Each flush inserts the raw events and upserts the summary tables
//!     in a single transaction.
//!   - If PostgreSQL is unreachable the buffer grows up to
//!     `buffer_limit`, then drops the oldest events. Analytics is
//!     best-effort and never blocks the coordinator's hot path.
//!
//! Structural difference from Go: the buffering/flush-scheduling loop
//! (testable without a database) is split from [`PgSink`]'s actual SQL
//! (untestable without a live Postgres) behind the [`SinkDb`] trait —
//! same shape `retention.rs`'s `RetentionDb` already established in
//! this crate.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use helion_events::{Event as BusEvent, EventBus};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Tunable parameters for the analytics sink's buffering behaviour.
#[derive(Debug, Clone, Copy)]
pub struct SinkConfig {
    /// Events per flush.
    pub batch_size: usize,
    /// Max time between flushes.
    pub flush_interval: Duration,
    /// Max in-memory buffer before the oldest events are dropped.
    pub buffer_limit: usize,
}

impl Default for SinkConfig {
    fn default() -> Self {
        Self {
            batch_size: 100,
            flush_interval: Duration::from_millis(500),
            buffer_limit: 10_000,
        }
    }
}

/// The narrow "flush a batch" surface [`Sink`] needs — implemented for
/// real by [`crate::pg_sink::PgSink`] and by a mock in tests.
#[async_trait::async_trait]
pub trait SinkDb: Send + Sync {
    async fn flush_batch(&self, batch: &[BusEvent]) -> Result<(), sqlx::Error>;
}

#[async_trait::async_trait]
impl<D: SinkDb + ?Sized> SinkDb for Arc<D> {
    async fn flush_batch(&self, batch: &[BusEvent]) -> Result<(), sqlx::Error> {
        (**self).flush_batch(batch).await
    }
}

struct State {
    cfg: SinkConfig,
    buf: StdMutex<Vec<BusEvent>>,
}

impl State {
    /// Appends `evt`, dropping the oldest buffered event if already at
    /// `buffer_limit`. Returns the batch to flush if this push filled it.
    fn append_and_maybe_take(&self, evt: BusEvent) -> Option<Vec<BusEvent>> {
        let mut buf = self.buf.lock().expect("sink buffer lock poisoned");
        if buf.len() >= self.cfg.buffer_limit {
            buf.remove(0);
            tracing::warn!("analytics sink: buffer full, dropping oldest event");
        }
        buf.push(evt);
        if buf.len() >= self.cfg.batch_size {
            Some(std::mem::take(&mut *buf))
        } else {
            None
        }
    }

    fn take_all(&self) -> Option<Vec<BusEvent>> {
        let mut buf = self.buf.lock().expect("sink buffer lock poisoned");
        if buf.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut *buf))
        }
    }

    /// Puts a failed batch back at the front of the buffer (best-effort;
    /// truncated to whatever space remains under `buffer_limit`).
    fn rebuffer(&self, mut batch: Vec<BusEvent>) {
        let mut buf = self.buf.lock().expect("sink buffer lock poisoned");
        let space = self.cfg.buffer_limit.saturating_sub(buf.len());
        if space == 0 {
            return;
        }
        if batch.len() > space {
            batch.truncate(space);
        }
        batch.extend(std::mem::take(&mut *buf));
        *buf = batch;
    }
}

/// Consumes events from an [`EventBus`] and persists them via a
/// [`SinkDb`]. Call [`Sink::start`] to begin; dropping or calling
/// [`Sink::stop`] ends the background task after a final flush.
pub struct Sink<D: SinkDb + 'static> {
    db: Arc<D>,
    state: Arc<State>,
    cancel: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl<D: SinkDb + 'static> Sink<D> {
    pub fn new(db: D, cfg: SinkConfig) -> Self {
        Self {
            db: Arc::new(db),
            state: Arc::new(State {
                cfg,
                buf: StdMutex::new(Vec::with_capacity(cfg.batch_size)),
            }),
            cancel: None,
            task: None,
        }
    }

    /// Subscribes to every topic on `bus` and begins the background
    /// flush loop.
    pub fn start(&mut self, bus: &EventBus) {
        let mut sub = bus.subscribe(["*"]);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let state = self.state.clone();
        let db = self.db.clone();

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(state.cfg.flush_interval);
            ticker.tick().await; // first tick fires immediately; nothing to flush yet

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => break,
                    maybe_evt = sub.recv() => {
                        match maybe_evt {
                            Some(evt) => {
                                if let Some(batch) = state.append_and_maybe_take(evt) {
                                    flush_or_rebuffer(&db, &state, batch, "batch").await;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = ticker.tick() => {
                        if let Some(batch) = state.take_all() {
                            flush_or_rebuffer(&db, &state, batch, "timed").await;
                        }
                    }
                }
            }

            if let Some(remaining) = state.take_all() {
                let dropped = remaining.len();
                if let Err(err) = db.flush_batch(&remaining).await {
                    tracing::warn!(dropped, %err, "analytics sink: final flush failed");
                }
            }
        });

        self.cancel = Some(cancel_tx);
        self.task = Some(task);
        tracing::info!(
            batch_size = self.state.cfg.batch_size,
            flush_interval = ?self.state.cfg.flush_interval,
            buffer_limit = self.state.cfg.buffer_limit,
            "analytics sink started"
        );
    }

    /// Signals the background loop to stop, and waits for its final
    /// flush to complete.
    pub async fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

async fn flush_or_rebuffer<D: SinkDb>(db: &D, state: &State, batch: Vec<BusEvent>, kind: &str) {
    if let Err(err) = db.flush_batch(&batch).await {
        tracing::warn!(events = batch.len(), kind, %err, "analytics sink: flush failed");
        state.rebuffer(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex as AsyncMutex;

    #[derive(Default)]
    struct MockDb {
        flushes: AsyncMutex<Vec<usize>>,
        fail_first_n: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SinkDb for MockDb {
        async fn flush_batch(&self, batch: &[BusEvent]) -> Result<(), sqlx::Error> {
            if self.fail_first_n.load(Ordering::SeqCst) > 0 {
                self.fail_first_n.fetch_sub(1, Ordering::SeqCst);
                return Err(sqlx::Error::RowNotFound);
            }
            self.flushes.lock().await.push(batch.len());
            Ok(())
        }
    }

    fn evt(topic: &str) -> BusEvent {
        BusEvent::new(topic, json!({}))
    }

    #[tokio::test]
    async fn flushes_immediately_when_batch_size_reached() {
        let bus = EventBus::default();
        let mut sink = Sink::new(
            MockDb::default(),
            SinkConfig {
                batch_size: 3,
                flush_interval: Duration::from_secs(3600),
                buffer_limit: 100,
            },
        );
        sink.start(&bus);

        for _ in 0..3 {
            bus.publish(evt("job.completed"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        sink.stop().await;

        assert_eq!(*sink.db.flushes.lock().await, vec![3]);
    }

    #[tokio::test]
    async fn final_flush_drains_partial_buffer_on_stop() {
        let bus = EventBus::default();
        let mut sink = Sink::new(
            MockDb::default(),
            SinkConfig {
                batch_size: 100,
                flush_interval: Duration::from_secs(3600),
                buffer_limit: 100,
            },
        );
        sink.start(&bus);

        bus.publish(evt("job.completed"));
        bus.publish(evt("job.failed"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        sink.stop().await;

        assert_eq!(*sink.db.flushes.lock().await, vec![2]);
    }

    #[tokio::test]
    async fn failed_flush_rebuffers_for_retry() {
        let bus = EventBus::default();
        let db = MockDb {
            fail_first_n: AtomicUsize::new(1),
            ..Default::default()
        };
        let mut sink = Sink::new(
            db,
            SinkConfig {
                batch_size: 1,
                flush_interval: Duration::from_secs(3600),
                buffer_limit: 100,
            },
        );
        sink.start(&bus);

        bus.publish(evt("job.completed"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        sink.stop().await;

        // First attempt failed and was rebuffered; the final flush on
        // stop() picks it back up and succeeds.
        assert_eq!(*sink.db.flushes.lock().await, vec![1]);
    }

    #[test]
    fn buffer_full_drops_oldest() {
        let state = State {
            cfg: SinkConfig {
                batch_size: 100,
                flush_interval: Duration::from_secs(1),
                buffer_limit: 2,
            },
            buf: StdMutex::new(vec![]),
        };
        assert!(state.append_and_maybe_take(evt("a")).is_none());
        assert!(state.append_and_maybe_take(evt("b")).is_none());
        assert!(state.append_and_maybe_take(evt("c")).is_none());
        let buf = state.buf.lock().unwrap();
        assert_eq!(buf.len(), 2);
        assert_eq!(buf[0].topic, "b");
        assert_eq!(buf[1].topic, "c");
    }
}
