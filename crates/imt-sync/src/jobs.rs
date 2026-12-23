//! Per-account IMAP job queue with soft priority (user before background).

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use imt_core::{Flag, FolderId, MessageBody, MessageId};

use crate::error::{Result, SyncError};

/// How long `submit` waits for the account worker before failing.
pub const JOB_SUBMIT_TIMEOUT: Duration = Duration::from_secs(45);

/// Whether a job was triggered by the user or by background sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Folder open, body fetch, flag/move/delete — runs first.
    User,
    /// Backfill, IDLE resync, auto-refresh — runs when no user work waits.
    Background,
}

/// IMAP work executed on the account worker's single session.
pub enum AccountJob {
    /// Download and persist a message body.
    FetchBody {
        message_id: MessageId,
        reply: oneshot::Sender<Result<MessageBody>>,
    },
    /// Envelope-sync one folder.
    SyncFolder {
        folder_id: FolderId,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Add or remove a flag on a message.
    SetFlag {
        message_id: MessageId,
        flag: Flag,
        add: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Move a message to another folder.
    Move {
        message_id: MessageId,
        dest_folder_id: FolderId,
        reply: oneshot::Sender<Result<()>>,
    },
    /// EXPUNGE all messages in a folder (empty trash).
    EmptyTrash {
        folder_id: FolderId,
        reply: oneshot::Sender<Result<()>>,
    },
    /// APPEND raw RFC 822 into a folder path.
    Append {
        folder_path: String,
        raw: Vec<u8>,
        flags: Vec<Flag>,
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Job plus its soft-priority lane.
pub struct EnqueuedJob {
    /// User vs background.
    pub kind: JobKind,
    /// Work to run on the shared session.
    pub job: AccountJob,
}

/// Sender half used by `SyncEngine` to reach the account worker.
pub type JobSender = mpsc::UnboundedSender<EnqueuedJob>;
/// Receiver half owned by the account worker.
pub type JobReceiver = mpsc::UnboundedReceiver<EnqueuedJob>;

/// Create a job channel for one account worker.
pub fn job_channel() -> (JobSender, JobReceiver) {
    mpsc::unbounded_channel()
}

/// FIFO queues with soft priority: user jobs always leave before background.
#[derive(Debug, Default)]
pub struct JobQueue<T> {
    user: VecDeque<T>,
    background: VecDeque<T>,
}

impl<T> JobQueue<T> {
    /// Empty queue.
    pub fn new() -> Self {
        Self {
            user: VecDeque::new(),
            background: VecDeque::new(),
        }
    }

    /// Enqueue a job on the lane matching `kind`.
    pub fn push(&mut self, kind: JobKind, job: T) {
        match kind {
            JobKind::User => self.user.push_back(job),
            JobKind::Background => self.background.push_back(job),
        }
    }

    /// Next job: user FIFO first, else background FIFO.
    pub fn pop_next(&mut self) -> Option<(JobKind, T)> {
        if let Some(job) = self.user.pop_front() {
            return Some((JobKind::User, job));
        }
        self.background
            .pop_front()
            .map(|job| (JobKind::Background, job))
    }

    /// True when any user job is waiting (background should yield).
    pub fn has_user(&self) -> bool {
        !self.user.is_empty()
    }

    /// True when nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.user.is_empty() && self.background.is_empty()
    }

    /// Number of waiting user jobs.
    pub fn user_len(&self) -> usize {
        self.user.len()
    }

    /// Number of waiting background jobs.
    pub fn background_len(&self) -> usize {
        self.background.len()
    }
}

impl AccountJob {
    /// Short label for logs (no ids in the name itself).
    pub fn kind_label(&self) -> &'static str {
        match self {
            AccountJob::FetchBody { .. } => "FetchBody",
            AccountJob::SyncFolder { .. } => "SyncFolder",
            AccountJob::SetFlag { .. } => "SetFlag",
            AccountJob::Move { .. } => "Move",
            AccountJob::EmptyTrash { .. } => "EmptyTrash",
            AccountJob::Append { .. } => "Append",
        }
    }
}

/// Pull every pending channel message into the priority queue.
/// Newer `FetchBody` jobs cancel older queued `FetchBody` ones (latest-wins).
pub fn drain_jobs(rx: &mut JobReceiver, queue: &mut JobQueue<AccountJob>) {
    while let Ok(EnqueuedJob { kind, job }) = rx.try_recv() {
        push_coalesced(queue, kind, job);
    }
}

/// Enqueue `job`, cancelling any waiting `FetchBody` when `job` is a newer body fetch.
pub fn push_coalesced(queue: &mut JobQueue<AccountJob>, kind: JobKind, job: AccountJob) {
    if matches!(job, AccountJob::FetchBody { .. }) {
        cancel_queued_fetch_bodies(queue);
    }
    queue.push(kind, job);
}

fn cancel_queued_fetch_bodies(queue: &mut JobQueue<AccountJob>) {
    let mut kept = JobQueue::new();
    while let Some((kind, job)) = queue.pop_next() {
        match job {
            AccountJob::FetchBody { reply, .. } => {
                let _ = reply.send(Err(SyncError::Cancelled));
            }
            other => kept.push(kind, other),
        }
    }
    *queue = kept;
}

/// Background chunks may start only when no user work is waiting.
pub fn may_run_background<T>(queue: &JobQueue<T>) -> bool {
    !queue.has_user()
}

/// Enqueue a job without waiting for its reply (fire-and-forget).
pub fn enqueue(tx: &JobSender, kind: JobKind, job: AccountJob) -> Result<()> {
    tx.send(EnqueuedJob { kind, job })
        .map_err(|_| SyncError::Other("account worker not running".into()))
}

/// Submit a job and wait for its reply (with [`JOB_SUBMIT_TIMEOUT`]).
pub async fn submit<T>(
    tx: &JobSender,
    kind: JobKind,
    build: impl FnOnce(oneshot::Sender<Result<T>>) -> AccountJob,
) -> Result<T> {
    submit_with_timeout(tx, kind, JOB_SUBMIT_TIMEOUT, build).await
}

/// Submit a job and wait up to `timeout` for the account worker reply.
pub async fn submit_with_timeout<T>(
    tx: &JobSender,
    kind: JobKind,
    timeout: Duration,
    build: impl FnOnce(oneshot::Sender<Result<T>>) -> AccountJob,
) -> Result<T> {
    let (reply_tx, reply_rx) = oneshot::channel();
    let job = build(reply_tx);
    let label = job.kind_label();
    let kind_label = match kind {
        JobKind::User => "user",
        JobKind::Background => "background",
    };
    let submitted = std::time::Instant::now();
    tracing::info!(
        target: "imt-sync::jobs",
        job = label,
        lane = kind_label,
        "job submitted"
    );
    tx.send(EnqueuedJob { kind, job })
        .map_err(|_| SyncError::Other("account worker not running".into()))?;
    let result = match tokio::time::timeout(timeout, reply_rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(SyncError::Cancelled),
        Err(_) => Err(SyncError::Other(format!(
            "IMAP job timed out after {}s",
            timeout.as_secs().max(1)
        ))),
    };
    tracing::info!(
        target: "imt-sync::jobs",
        job = label,
        lane = kind_label,
        wait_ms = submitted.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        "job reply"
    );
    result
}

/// Reply to a job with an error (worker unavailable / cancelled / connect failed).
pub fn fail_job(job: AccountJob, err: SyncError) {
    match job {
        AccountJob::FetchBody { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        AccountJob::SyncFolder { reply, .. }
        | AccountJob::SetFlag { reply, .. }
        | AccountJob::Move { reply, .. }
        | AccountJob::EmptyTrash { reply, .. }
        | AccountJob::Append { reply, .. } => {
            let _ = reply.send(Err(err));
        }
    }
}

/// Drain the channel and fail every waiting job.
pub fn fail_pending(rx: &mut JobReceiver, err: impl Fn() -> SyncError) {
    while let Ok(EnqueuedJob { job, .. }) = rx.try_recv() {
        fail_job(job, err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_job_runs_before_background_job() {
        // Given: a backfill and a body fetch both waiting
        let mut q = JobQueue::new();
        q.push(JobKind::Background, "backfill");
        q.push(JobKind::User, "body_fetch");

        // When: the worker picks the next job
        let next = q.pop_next();

        // Then: the body fetch runs first
        assert_eq!(next, Some((JobKind::User, "body_fetch")));
    }

    #[test]
    fn user_writes_run_in_order() {
        // Given: flag then move requested for the same message
        let mut q = JobQueue::new();
        q.push(JobKind::User, "flag");
        q.push(JobKind::User, "move");

        // When: the queue runs
        let first = q.pop_next();
        let second = q.pop_next();

        // Then: the flag is set before the move, and both apply
        assert_eq!(first, Some((JobKind::User, "flag")));
        assert_eq!(second, Some((JobKind::User, "move")));
    }

    #[test]
    fn background_chunk_yields_to_user_job() {
        // Given: a multi-chunk backfill in progress (between chunks)
        let mut q = JobQueue::new();

        // When: a body fetch is requested
        q.push(JobKind::User, "body_fetch");

        // Then: the next background chunk must not start
        assert!(!may_run_background(&q));
        assert_eq!(q.pop_next().map(|(_, j)| j), Some("body_fetch"));
    }

    #[tokio::test]
    async fn submit_times_out_when_worker_never_replies() {
        // Given: a job is submitted to an account worker that never replies
        let (tx, _rx) = job_channel();

        // When: the submit timeout elapses
        let result = submit_with_timeout(
            &tx,
            JobKind::User,
            Duration::from_millis(50),
            |reply| AccountJob::EmptyTrash {
                folder_id: FolderId::new(),
                reply,
            },
        )
        .await;

        // Then: submit returns an error (caller can clear in_flight)
        assert!(result.is_err(), "expected timeout error, got {result:?}");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.to_ascii_lowercase().contains("timed out")
                || msg.to_ascii_lowercase().contains("timeout"),
            "expected timeout wording, got: {msg}"
        );
    }

    #[test]
    fn enqueue_returns_without_waiting_for_worker() {
        // Given: a job channel whose worker never replies
        let (tx, _rx) = job_channel();
        let (reply_tx, _reply_rx) = oneshot::channel();

        // When: a background sync is enqueued fire-and-forget
        let result = enqueue(
            &tx,
            JobKind::Background,
            AccountJob::EmptyTrash {
                folder_id: FolderId::new(),
                reply: reply_tx,
            },
        );

        // Then: enqueue returns immediately (caller is not blocked on IMAP)
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn user_job_arriving_mid_batch_runs_before_remaining_background() {
        // Given: two background jobs already queued
        let (tx, mut rx) = job_channel();
        let mut pending = JobQueue::new();
        let (bg1_tx, _bg1_rx) = oneshot::channel();
        let (bg2_tx, _bg2_rx) = oneshot::channel();
        let (user_tx, _user_rx) = oneshot::channel();
        pending.push(
            JobKind::Background,
            AccountJob::EmptyTrash {
                folder_id: FolderId::new(),
                reply: bg1_tx,
            },
        );
        pending.push(
            JobKind::Background,
            AccountJob::EmptyTrash {
                folder_id: FolderId::new(),
                reply: bg2_tx,
            },
        );

        let mut order = Vec::new();
        let mut user_reply = Some(user_tx);

        // When: the worker runs the batch and a user job arrives during the first job
        // (same drain-after-each-job pattern as account_task::run_pending_jobs)
        while let Some((_kind, job)) = pending.pop_next() {
            let label = job.kind_label().to_string();
            order.push(label);
            if let Some(reply) = user_reply.take() {
                let _ = tx.send(EnqueuedJob {
                    kind: JobKind::User,
                    job: AccountJob::FetchBody {
                        message_id: MessageId::new(),
                        reply,
                    },
                });
            }
            fail_job(job, SyncError::Cancelled);
            drain_jobs(&mut rx, &mut pending);
        }

        // Then: user FetchBody runs before the remaining background job
        assert_eq!(
            order,
            vec!["EmptyTrash", "FetchBody", "EmptyTrash"],
            "user job must cut in after the in-flight job, before remaining background"
        );
    }

    #[test]
    fn newer_fetch_body_supersedes_queued_fetch_body() {
        // Given: FetchBody for message A is waiting in the job queue
        let id_a = MessageId::new();
        let id_b = MessageId::new();
        let (reply_a_tx, mut reply_a_rx) = oneshot::channel();
        let (reply_b_tx, reply_b_rx) = oneshot::channel();
        let mut q = JobQueue::new();
        q.push(
            JobKind::User,
            AccountJob::FetchBody {
                message_id: id_a,
                reply: reply_a_tx,
            },
        );

        // When: FetchBody for message B is enqueued (via drain / coalesce)
        push_coalesced(
            &mut q,
            JobKind::User,
            AccountJob::FetchBody {
                message_id: id_b,
                reply: reply_b_tx,
            },
        );

        // Then: A is cancelled/failed and B is the next FetchBody to run
        let a_err = reply_a_rx
            .try_recv()
            .expect("A must be failed immediately");
        assert!(matches!(a_err, Err(SyncError::Cancelled)));
        let next = q.pop_next().expect("B must still be queued");
        match next.1 {
            AccountJob::FetchBody { message_id, reply } => {
                assert_eq!(message_id, id_b);
                // B's oneshot must still be live (not cancelled)
                assert!(!reply.is_closed());
                let _ = reply.send(Err(SyncError::Cancelled));
            }
            other => panic!("expected FetchBody B, got {}", other.kind_label()),
        }
        let _ = reply_b_rx;
        assert!(q.is_empty());
    }
}
