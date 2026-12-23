//! Latest-wins queue and worker for on-demand IMAP message body fetches.

use std::sync::{Arc, Mutex};

use imt_core::MessageId;
use imt_sync::SyncEngine;
use tokio::sync::Notify;

use crate::snapshot::Snapshot;

#[derive(Default)]
struct BodyFetchState {
    pending: Option<MessageId>,
    in_flight: Option<MessageId>,
    closed: bool,
}

/// Latest-wins queue for on-demand message body fetches.
///
/// Enqueuing a new `MessageId` supersedes any stale unstarted request so the
/// currently selected message always loads next instead of waiting behind
/// skipped messages in FIFO order.
#[derive(Clone, Default)]
pub struct BodyFetchQueue {
    inner: Arc<Mutex<BodyFetchState>>,
    notify: Arc<Notify>,
}

impl BodyFetchQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Schedule `id` as the next body to fetch, replacing any stale pending request.
    pub fn enqueue(&self, id: MessageId) {
        {
            let mut state = self.inner.lock().unwrap();
            if state.closed || state.in_flight == Some(id) || state.pending == Some(id) {
                return;
            }
            state.pending = Some(id);
        }
        self.notify.notify_one();
    }

    /// Wait for and claim the next pending `MessageId`, or `None` once closed.
    pub async fn next(&self) -> Option<MessageId> {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = self.inner.lock().unwrap();
                if let Some(id) = state.pending.take() {
                    state.in_flight = Some(id);
                    return Some(id);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Mark an in-flight body fetch as finished.
    pub fn complete(&self, id: MessageId) {
        let mut state = self.inner.lock().unwrap();
        if state.in_flight == Some(id) {
            state.in_flight = None;
        }
    }

    /// Close the queue so waiting workers exit cleanly.
    pub fn close(&self) {
        {
            let mut state = self.inner.lock().unwrap();
            state.closed = true;
            state.pending = None;
        }
        self.notify.notify_waiters();
    }

    /// True if `id` is currently queued or in-flight.
    pub fn is_in_flight(&self, id: MessageId) -> bool {
        let state = self.inner.lock().unwrap();
        state.in_flight == Some(id) || state.pending == Some(id)
    }

    /// Number of queued or in-flight body fetches (0, 1, or 2 in latest-wins mode).
    pub fn pending_count(&self) -> usize {
        let state = self.inner.lock().unwrap();
        usize::from(state.pending.is_some()) + usize::from(state.in_flight.is_some())
    }

    /// Currently queued (unstarted) message id, if any.
    #[cfg(test)]
    pub fn pending(&self) -> Option<MessageId> {
        self.inner.lock().unwrap().pending
    }
}

/// Run a latest-wins body-fetch loop against `queue`, invoking `fetch` for each
/// claimed message id until the queue is closed.
pub async fn run_body_fetch_loop<F, Fut>(queue: BodyFetchQueue, mut fetch: F)
where
    F: FnMut(MessageId) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    while let Some(mid) = queue.next().await {
        fetch(mid).await;
        queue.complete(mid);
    }
}

/// Dedicated worker for on-demand body fetches using latest-wins scheduling.
pub async fn body_fetch_worker(
    engine: Arc<SyncEngine>,
    snapshot: Snapshot,
    queue: BodyFetchQueue,
) {
    run_body_fetch_loop(queue, |mid| {
        let engine = engine.clone();
        let snapshot = snapshot.clone();
        async move {
            if snapshot.get_body(mid).is_some() {
                return;
            }
            match engine.fetch_body(mid).await {
                Ok(body) => snapshot.put_body(mid, body),
                // Superseded / cancelled body fetches are silent (latest-wins + skim).
                Err(imt_sync::SyncError::Cancelled) => {}
                Err(e) => snapshot.push_notification(format!("Fetch body failed: {}", e)),
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasource::SyncDataSource;
    use crate::test_fixtures::temp_db;
    use imt_core::MessageBody;
    use imt_tui::DataSource;
    use tokio::sync::{mpsc, oneshot, Notify};

    fn given_body_fetch_queue() -> BodyFetchQueue {
        BodyFetchQueue::new()
    }

    fn when_messages_are_enqueued(queue: &BodyFetchQueue, ids: &[MessageId]) {
        for &id in ids {
            queue.enqueue(id);
        }
    }

    #[tokio::test]
    async fn latest_selected_message_is_fetched_next_and_supersedes_stale_requests() {
        // Tests that when a body fetch is in flight and the user selects several
        // other messages (A, B, C), stale requests (A, B) are replaced so the
        // latest selected message (C) is fetched next instead of FIFO order.
        let queue = given_body_fetch_queue();
        let in_flight_id = MessageId::new();
        let stale_a = MessageId::new();
        let stale_b = MessageId::new();
        let latest_c = MessageId::new();

        let fetched = Arc::new(Mutex::new(Vec::new()));
        let first_started = Arc::new(Notify::new());
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

        let worker_queue = queue.clone();
        let worker_fetched = fetched.clone();
        let worker_started = first_started.clone();
        let worker_release = release_rx.clone();
        let handle = tokio::spawn(async move {
            run_body_fetch_loop(worker_queue, move |mid| {
                let fetched = worker_fetched.clone();
                let started = worker_started.clone();
                let release = worker_release.clone();
                async move {
                    fetched.lock().unwrap().push(mid);
                    if mid == in_flight_id {
                        started.notify_one();
                        if let Some(rx) = release.lock().await.take() {
                            let _ = rx.await;
                        }
                    }
                }
            })
            .await;
        });

        // Given: first fetch is actively in flight
        when_messages_are_enqueued(&queue, &[in_flight_id]);
        first_started.notified().await;

        // When: user rapidly requests A, B, then settles on C while first fetch runs
        when_messages_are_enqueued(&queue, &[stale_a, stale_b, latest_c]);
        assert_eq!(queue.pending(), Some(latest_c));

        // When: in-flight fetch finishes and queue drains
        let _ = release_tx.send(());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        queue.close();
        handle.await.unwrap();

        // Then: latest selected message C is fetched next and stale A, B are skipped
        assert_eq!(*fetched.lock().unwrap(), vec![in_flight_id, latest_c]);
    }

    #[tokio::test]
    async fn request_body_skips_already_cached_message() {
        // Tests that SyncDataSource::request_body does not enqueue a fetch when
        // the message body is already present in the snapshot cache.
        let (path, db) = temp_db("imt-body-cache").await;
        let snapshot = Snapshot::new();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let data = SyncDataSource::new(snapshot.clone(), db, cmd_tx);

        // Given: a message whose body is already cached in Snapshot
        let cached_id = MessageId::new();
        snapshot.put_body(
            cached_id,
            MessageBody {
                text_plain: Some("cached".into()),
                text_html: None,
                attachments: Vec::new(),
            },
        );

        // When: request_body is called for the cached message
        data.request_body(cached_id);

        // Then: nothing is enqueued in the body fetch queue
        assert_eq!(data.body_fetch_queue.pending(), None);

        let _ = std::fs::remove_file(&path);
    }
}
