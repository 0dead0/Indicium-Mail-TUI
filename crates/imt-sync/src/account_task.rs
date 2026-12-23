//! Per-account async worker loop.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::select;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, info, warn};

use imt_core::{
    Account, AccountId, Address, Flag, Folder, FolderId, FolderRole, Message, MessageHeaders,
    MessageId, SyncEvent, Uid,
};
use imt_net::backend::{EnvelopeFetch, FolderInfo, IdleEvent, MailBackend};
use imt_net::ImapBackend;
use imt_store::{Db, FolderRepo, MessageRepo};

use crate::backfill::{
    may_backfill_in_phase, pick_backfill_folder, seed_backfill_cursor_if_needed, SyncPhase,
};
use crate::imap_ops;
use crate::error::SyncError;
use crate::jobs::{
    drain_jobs, fail_pending, may_run_background, AccountJob, JobQueue, JobReceiver,
};
use std::time::Instant;
use crate::password::{ensure_fresh_tokens, imap_provider_for};
use crate::reconcile::reconcile_vanished_uids;
use crate::snippet::make_snippet;
use crate::uid_window::{backfill_chunk, envelope_sync_range, INITIAL_SYNC_UID_WINDOW};

const SNIPPET_MAX: usize = 256;
const BACKOFF_INITIAL_SECS: u64 = 5;
const BACKOFF_MAX_SECS: u64 = 300;
/// Quiet IDLE time before attempting one historical backfill chunk.
const BACKFILL_IDLE_SECS: u64 = 45;

/// Convert `imt_net::FolderInfo` into `imt_core::Folder`, preserving any
/// existing `uid_next` / counts so we don't blindly trust the LIST
/// response and skip a needed envelope fetch.
fn to_folder(
    account_id: AccountId,
    id: FolderId,
    info: &FolderInfo,
    existing: Option<&Folder>,
) -> Folder {
    let (uid_next, message_count, unread_count) = match existing {
        Some(f) => (f.uid_next, f.message_count, f.unread_count),
        None => (0, 0, 0),
    };
    Folder {
        id,
        account_id,
        path: info.path.clone(),
        name: info.name.clone(),
        role: info.role,
        uid_validity: info.uid_validity,
        uid_next,
        message_count,
        unread_count,
    }
}

/// Folder to envelope-sync at connect before IDLE (Inbox, else first folder).
fn primary_folder_for_sync(folders: &[Folder]) -> Option<&Folder> {
    folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .or_else(|| folders.first())
}

/// Whether this stored folder may be SELECT/envelope-synced.
fn should_envelope_sync(folder: &Folder) -> bool {
    imt_net::is_selectable_mailbox(&folder.path, false)
}

/// Convert an envelope fetch into a fresh `Message` (new MessageId).
fn to_message(account_id: AccountId, folder_id: FolderId, env: EnvelopeFetch) -> Message {
    let snippet = if env.snippet.is_empty() {
        make_snippet(&env.headers.subject, SNIPPET_MAX)
    } else {
        make_snippet(&env.snippet, SNIPPET_MAX)
    };
    Message {
        id: MessageId::new(),
        account_id,
        folder_id,
        thread_id: None,
        uid: Uid(env.uid),
        headers: env.headers,
        flags: env.flags,
        size: env.size,
        body: None,
        has_attachments: env.has_attachments,
        snippet,
        internal_date: env.internal_date,
    }
}

/// Configuration for a spawned account worker.
pub struct AccountTaskCtx {
    /// Database handle.
    pub db: Arc<Db>,
    /// Sink for `SyncEvent`s.
    pub tx: mpsc::UnboundedSender<SyncEvent>,
    /// Cancellation signal.
    pub cancel: Arc<Notify>,
    /// Account being synchronised.
    pub account: Account,
    /// User/background IMAP jobs from `SyncEngine` (single shared session).
    pub jobs: JobReceiver,
}

/// Run the per-account loop until cancelled.
pub async fn run(mut ctx: AccountTaskCtx) {
    let mut backoff = BACKOFF_INITIAL_SECS;
    loop {
        let result = run_once(&mut ctx).await;
        match result {
            Ok(()) => {
                fail_pending(&mut ctx.jobs, || SyncError::Cancelled);
                return;
            }
            Err(SyncErrorReason::Cancelled) => {
                fail_pending(&mut ctx.jobs, || SyncError::Cancelled);
                return;
            }
            Err(SyncErrorReason::Other(msg)) => {
                error!(target: "imt-sync::account_task", account = ?ctx.account.id, "{}", msg);
                fail_pending(&mut ctx.jobs, || {
                    SyncError::Other(format!("IMAP unavailable: {msg}"))
                });
                let _ = ctx.tx.send(SyncEvent::Error {
                    account_id: Some(ctx.account.id),
                    message: msg.clone(),
                });
                let _ = ctx.tx.send(SyncEvent::AccountDisconnected {
                    account_id: ctx.account.id,
                    reason: msg,
                });
                let sleep = Duration::from_secs(backoff);
                select! {
                    _ = ctx.cancel.notified() => {
                        fail_pending(&mut ctx.jobs, || SyncError::Cancelled);
                        return;
                    }
                    _ = tokio::time::sleep(sleep) => {}
                }
                backoff = (backoff * 2).min(BACKOFF_MAX_SECS);
            }
        }
    }
}

enum SyncErrorReason {
    Cancelled,
    Other(String),
}

impl std::fmt::Display for SyncErrorReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncErrorReason::Cancelled => f.write_str("cancelled"),
            SyncErrorReason::Other(s) => f.write_str(s),
        }
    }
}

async fn run_once(ctx: &mut AccountTaskCtx) -> std::result::Result<(), SyncErrorReason> {
    let _ = ctx.tx.send(SyncEvent::AccountConnecting {
        account_id: ctx.account.id,
    });

    if let Err(e) = ensure_fresh_tokens(&ctx.account).await {
        return Err(SyncErrorReason::Other(format!("token refresh: {e}")));
    }
    let provider = imap_provider_for(&ctx.account);
    let mut backend = ImapBackend::new(ctx.account.clone(), provider);
    backend
        .connect()
        .await
        .map_err(|e| SyncErrorReason::Other(format!("connect: {}", e)))?;

    let _ = ctx.tx.send(SyncEvent::AccountConnected {
        account_id: ctx.account.id,
    });

    let folders = sync_folder_list(ctx, &mut backend).await?;

    // Connect: sync primary (Inbox) only, then IDLE. Other folders sync on
    // demand when opened while stale, or via current-folder refresh / SyncAccount
    // (bulk polls skip All Mail).
    let primary = primary_folder_for_sync(&folders);
    if let Some(f) = primary {
        if ctx.cancel.notified_now() {
            return Err(SyncErrorReason::Cancelled);
        }
        if let Err(e) = sync_one_folder(ctx, &mut backend, f).await {
            warn!(target: "imt-sync::account_task", "folder sync {}: {}", f.path, e);
            let _ = ctx.tx.send(SyncEvent::Error {
                account_id: Some(ctx.account.id),
                message: format!("folder {}: {}", f.path, e),
            });
        }
    }

    // Drain any jobs that arrived during connect before entering IDLE.
    let mut pending = JobQueue::<AccountJob>::new();
    drain_jobs(&mut ctx.jobs, &mut pending);
    run_pending_jobs(ctx, &mut backend, &mut pending).await;

    let inbox_path = match primary.map(|f| f.path.clone()) {
        Some(p) => p,
        None => {
            select! {
                _ = ctx.cancel.notified() => return Err(SyncErrorReason::Cancelled),
                _ = tokio::time::sleep(Duration::from_secs(60)) => return Ok(()),
            }
        }
    };

    info!(target: "imt-sync::account_task", "entering idle on {}", inbox_path);
    let mut idle = backend
        .idle(&inbox_path)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("idle: {}", e)))?;

    loop {
        select! {
            _ = ctx.cancel.notified() => {
                let _ = idle.done().await;
                return Err(SyncErrorReason::Cancelled);
            }
            maybe_job = ctx.jobs.recv() => {
                let Some(first) = maybe_job else {
                    let _ = idle.done().await;
                    return Err(SyncErrorReason::Cancelled);
                };
                let wake = Instant::now();
                info!(
                    target: "imt-sync::account_task",
                    account = ?ctx.account.id,
                    job = first.job.kind_label(),
                    "leaving idle for job"
                );
                let _ = idle.done().await;
                debug!(
                    target: "imt-sync::account_task",
                    elapsed_ms = wake.elapsed().as_millis() as u64,
                    "idle DONE"
                );
                pending.push(first.kind, first.job);
                drain_jobs(&mut ctx.jobs, &mut pending);
                run_pending_jobs(ctx, &mut backend, &mut pending).await;
                idle = backend
                    .idle(&inbox_path)
                    .await
                    .map_err(|e| SyncErrorReason::Other(format!("idle re-enter: {}", e)))?;
                info!(target: "imt-sync::account_task", "entering idle on {}", inbox_path);
            }
            ev = idle.next() => {
                match ev {
                    Ok(IdleEvent::Exists(_)) | Ok(IdleEvent::Expunge(_)) | Ok(IdleEvent::Flags(_)) => {
                        let _ = idle.done().await;
                        // User jobs first, then IDLE-driven inbox resync.
                        drain_jobs(&mut ctx.jobs, &mut pending);
                        run_pending_jobs(ctx, &mut backend, &mut pending).await;
                        let folders = sync_folder_list(ctx, &mut backend).await?;
                        if let Some(folder) = folders.iter().find(|f| f.path == inbox_path) {
                            if let Err(e) = sync_one_folder(ctx, &mut backend, folder).await {
                                let _ = ctx.tx.send(SyncEvent::Error {
                                    account_id: Some(ctx.account.id),
                                    message: format!("re-sync {}: {}", folder.path, e),
                                });
                            }
                        }
                        drain_jobs(&mut ctx.jobs, &mut pending);
                        run_pending_jobs(ctx, &mut backend, &mut pending).await;
                        idle = backend
                            .idle(&inbox_path)
                            .await
                            .map_err(|e| SyncErrorReason::Other(format!("idle re-enter: {}", e)))?;
                        info!(target: "imt-sync::account_task", "entering idle on {}", inbox_path);
                    }
                    Err(e) => {
                        return Err(SyncErrorReason::Other(format!("idle: {}", e)));
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(BACKFILL_IDLE_SECS)) => {
                debug_assert!(may_backfill_in_phase(SyncPhase::IdleQuiet));
                let _ = idle.done().await;
                drain_jobs(&mut ctx.jobs, &mut pending);
                run_pending_jobs(ctx, &mut backend, &mut pending).await;
                if may_run_background(&pending) {
                    if let Err(e) = run_one_backfill_chunk(ctx, &mut backend, &inbox_path).await {
                        warn!(target: "imt-sync::account_task", "backfill: {}", e);
                        let _ = ctx.tx.send(SyncEvent::Error {
                            account_id: Some(ctx.account.id),
                            message: format!("backfill: {}", e),
                        });
                    }
                    // After a chunk, prefer any user jobs that arrived mid-chunk.
                    drain_jobs(&mut ctx.jobs, &mut pending);
                    run_pending_jobs(ctx, &mut backend, &mut pending).await;
                }
                idle = backend
                    .idle(&inbox_path)
                    .await
                    .map_err(|e| SyncErrorReason::Other(format!("idle re-enter: {}", e)))?;
                info!(target: "imt-sync::account_task", "entering idle on {}", inbox_path);
            }
        }
    }
}

async fn run_pending_jobs<B: MailBackend>(
    ctx: &mut AccountTaskCtx,
    backend: &mut B,
    pending: &mut JobQueue<AccountJob>,
) {
    let user = pending.user_len();
    let background = pending.background_len();
    if user + background == 0 {
        return;
    }
    info!(
        target: "imt-sync::account_task",
        account = ?ctx.account.id,
        user_jobs = user,
        background_jobs = background,
        "draining job queue"
    );
    let batch = Instant::now();
    while let Some((kind, job)) = pending.pop_next() {
        debug!(
            target: "imt-sync::account_task",
            job = job.kind_label(),
            lane = ?kind,
            remaining_user = pending.user_len(),
            remaining_background = pending.background_len(),
            "dequeue job"
        );
        imap_ops::execute_job(&ctx.db, &ctx.tx, backend, ctx.account.id, job).await;
        // Late user jobs cut in before remaining background work.
        drain_jobs(&mut ctx.jobs, pending);
    }
    info!(
        target: "imt-sync::account_task",
        account = ?ctx.account.id,
        batch_ms = batch.elapsed().as_millis() as u64,
        "job queue drained"
    );
}

async fn sync_folder_list<B: MailBackend>(
    ctx: &AccountTaskCtx,
    backend: &mut B,
) -> std::result::Result<Vec<Folder>, SyncErrorReason> {
    let infos = backend
        .list_folders()
        .await
        .map_err(|e| SyncErrorReason::Other(format!("list folders: {}", e)))?;

    let folder_repo = FolderRepo::new(ctx.db.pool());
    let existing = folder_repo
        .list_by_account(ctx.account.id)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("list folders (db): {}", e)))?;
    let by_path: HashMap<String, &Folder> =
        existing.iter().map(|f| (f.path.clone(), f)).collect();

    let mut out = Vec::with_capacity(infos.len());
    let mut listed_paths = std::collections::HashSet::with_capacity(infos.len());
    for info in &infos {
        listed_paths.insert(info.path.clone());
        let prev = by_path.get(&info.path).copied();
        let id = prev.map(|f| f.id).unwrap_or_else(FolderId::new);
        let folder = to_folder(ctx.account.id, id, info, prev);
        folder_repo
            .upsert(&folder)
            .await
            .map_err(|e| SyncErrorReason::Other(format!("upsert folder: {}", e)))?;
        out.push(folder);
    }

    // Drop leftover rows (e.g. bare [Gmail]) no longer returned by LIST / never selectable.
    for old in &existing {
        if imt_net::should_retain_stored_folder(&old.path, &listed_paths) {
            continue;
        }
        if let Err(e) = folder_repo.delete(old.id).await {
            warn!(
                target: "imt-sync::account_task",
                path = %old.path,
                "prune non-listed folder: {}",
                e
            );
        }
    }

    let _ = ctx.tx.send(SyncEvent::FolderListUpdated {
        account_id: ctx.account.id,
    });
    Ok(out)
}

async fn sync_one_folder<B: MailBackend>(
    ctx: &AccountTaskCtx,
    backend: &mut B,
    folder: &Folder,
) -> std::result::Result<(), SyncErrorReason> {
    if !should_envelope_sync(folder) {
        return Ok(());
    }

    let _ = ctx.tx.send(SyncEvent::SyncStarted {
        account_id: ctx.account.id,
        folder_id: Some(folder.id),
    });

    let folder_repo = FolderRepo::new(ctx.db.pool());
    let stored = folder_repo
        .get(folder.id)
        .await
        .ok();
    let last_uid_next = stored.as_ref().map(|f| f.uid_next).unwrap_or(0);

    let state = backend
        .select_folder(&folder.path)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("select {}: {}", folder.path, e)))?;

    let needs_full_resync = stored
        .as_ref()
        .map(|s| s.uid_validity != 0 && s.uid_validity != state.uid_validity)
        .unwrap_or(false);

    // One-time attachment flag pass: uses the same recent-UID window as first
    // sync (not a full-history fetch). See `envelope_sync_range`.
    let need_attachment_scan = !folder_repo
        .attachments_scanned(folder.id)
        .await
        .unwrap_or(false);

    let Some(range) = envelope_sync_range(
        last_uid_next,
        state.uid_next,
        needs_full_resync,
        need_attachment_scan,
        INITIAL_SYNC_UID_WINDOW,
    ) else {
        // Empty folder or already caught up: still persist SELECT state so
        // first-pass empty mailboxes leave `uid_next == 0` (stale).
        let updated = Folder {
            uid_validity: state.uid_validity,
            uid_next: state.uid_next,
            message_count: state.exists,
            unread_count: state.unseen,
            ..folder.clone()
        };
        folder_repo
            .upsert(&updated)
            .await
            .map_err(|e| SyncErrorReason::Other(format!("update folder counts: {}", e)))?;
        if need_attachment_scan {
            let _ = folder_repo.mark_attachments_scanned(folder.id).await;
        }
        let msg_repo = MessageRepo::new(ctx.db.pool());
        let _ = seed_backfill_cursor_if_needed(
            &folder_repo,
            &msg_repo,
            folder.id,
            last_uid_next,
            state.uid_next,
            needs_full_resync,
            INITIAL_SYNC_UID_WINDOW,
        )
        .await;
        let _ = reconcile_vanished_uids(
            backend,
            &msg_repo,
            folder.id,
            &folder.path,
            ctx.account.keep_on_server,
            &ctx.tx,
        )
        .await;
        let _ = ctx.tx.send(SyncEvent::FolderCountsChanged {
            folder_id: folder.id,
            total: state.exists,
            unread: state.unseen,
        });
        let _ = ctx.tx.send(SyncEvent::SyncFinished {
            account_id: ctx.account.id,
            folder_id: Some(folder.id),
        });
        return Ok(());
    };

    let range_dbg = format!("{:?}", range);
    info!(
        target: "imt-sync::account_task",
        folder = %folder.path,
        range = %range_dbg,
        last_uid_next = last_uid_next,
        server_uid_next = state.uid_next,
        server_exists = state.exists,
        "fetching envelopes"
    );
    let envelopes = backend
        .fetch_envelopes(&folder.path, range)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("fetch envelopes: {}", e)))?;
    info!(
        target: "imt-sync::account_task",
        folder = %folder.path,
        count = envelopes.len(),
        "envelopes fetched"
    );

    let msg_repo = MessageRepo::new(ctx.db.pool());
    for env in envelopes {
        let existing = msg_repo
            .get_by_uid(folder.id, Uid(env.uid))
            .await
            .ok();
        let message = match existing {
            Some(mut m) => {
                m.flags = env.flags.clone();
                m.headers = env.headers.clone();
                m.size = env.size;
                m.internal_date = env.internal_date;
                m.has_attachments = m.has_attachments || env.has_attachments;
                m
            }
            None => to_message(ctx.account.id, folder.id, env),
        };
        let new_id = message.id;
        msg_repo
            .upsert_envelope(&message)
            .await
            .map_err(|e| SyncErrorReason::Other(format!("upsert message: {}", e)))?;
        let _ = ctx.tx.send(SyncEvent::MessageAdded {
            folder_id: folder.id,
            message_id: new_id,
            notify: true,
        });
    }

    let updated = Folder {
        uid_validity: state.uid_validity,
        uid_next: state.uid_next,
        message_count: state.exists,
        unread_count: state.unseen,
        ..folder.clone()
    };
    folder_repo
        .upsert(&updated)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("update folder counts: {}", e)))?;
    if need_attachment_scan {
        let _ = folder_repo.mark_attachments_scanned(folder.id).await;
    }
    let _ = seed_backfill_cursor_if_needed(
        &folder_repo,
        &msg_repo,
        folder.id,
        last_uid_next,
        state.uid_next,
        needs_full_resync,
        INITIAL_SYNC_UID_WINDOW,
    )
    .await;
    let _ = reconcile_vanished_uids(
        backend,
        &msg_repo,
        folder.id,
        &folder.path,
        ctx.account.keep_on_server,
        &ctx.tx,
    )
    .await;
    let _ = ctx.tx.send(SyncEvent::FolderCountsChanged {
        folder_id: folder.id,
        total: state.exists,
        unread: state.unseen,
    });
    let _ = ctx.tx.send(SyncEvent::SyncFinished {
        account_id: ctx.account.id,
        folder_id: Some(folder.id),
    });
    Ok(())
}

/// One historical backfill chunk while IDLE is quiet (does not move `uid_next`).
async fn run_one_backfill_chunk<B: MailBackend>(
    ctx: &AccountTaskCtx,
    backend: &mut B,
    idle_folder_path: &str,
) -> std::result::Result<(), SyncErrorReason> {
    let folder_repo = FolderRepo::new(ctx.db.pool());
    let msg_repo = MessageRepo::new(ctx.db.pool());
    let folders = folder_repo
        .list_by_account(ctx.account.id)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("list folders (db): {}", e)))?;

    for f in &folders {
        if f.uid_next == 0 || !should_envelope_sync(f) {
            continue;
        }
        if folder_repo.backfill_low(f.id).await.ok().flatten().is_some() {
            continue;
        }
        let _ = seed_backfill_cursor_if_needed(
            &folder_repo,
            &msg_repo,
            f.id,
            f.uid_next,
            f.uid_next,
            false,
            INITIAL_SYNC_UID_WINDOW,
        )
        .await;
    }

    let mut lows: HashMap<FolderId, u32> = HashMap::new();
    for f in &folders {
        if let Ok(Some(low)) = folder_repo.backfill_low(f.id).await {
            lows.insert(f.id, low);
        }
    }

    let Some(target) = pick_backfill_folder(&folders, |id| lows.get(&id).copied(), Some(idle_folder_path))
    else {
        return Ok(());
    };
    let Some(&low) = lows.get(&target.id) else {
        return Ok(());
    };
    let Some(chunk) = backfill_chunk(low, INITIAL_SYNC_UID_WINDOW) else {
        return Ok(());
    };

    let _ = ctx.tx.send(SyncEvent::SyncStarted {
        account_id: ctx.account.id,
        folder_id: Some(target.id),
    });

    info!(
        target: "imt-sync::account_task",
        folder = %target.path,
        range = ?chunk.range,
        backfill_low = low,
        "backfill chunk"
    );

    let state = backend
        .select_folder(&target.path)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("backfill select {}: {}", target.path, e)))?;

    let envelopes = backend
        .fetch_envelopes(&target.path, chunk.range)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("backfill fetch: {}", e)))?;

    for env in envelopes {
        let existing = msg_repo.get_by_uid(target.id, Uid(env.uid)).await.ok();
        let message = match existing {
            Some(mut m) => {
                m.flags = env.flags.clone();
                m.headers = env.headers.clone();
                m.size = env.size;
                m.internal_date = env.internal_date;
                m.has_attachments = m.has_attachments || env.has_attachments;
                m
            }
            None => to_message(ctx.account.id, target.id, env),
        };
        let new_id = message.id;
        msg_repo
            .upsert_envelope(&message)
            .await
            .map_err(|e| SyncErrorReason::Other(format!("backfill upsert: {}", e)))?;
        let _ = ctx.tx.send(SyncEvent::MessageAdded {
            folder_id: target.id,
            message_id: new_id,
            notify: false,
        });
    }

    folder_repo
        .set_backfill_low(target.id, chunk.new_backfill_low)
        .await
        .map_err(|e| SyncErrorReason::Other(format!("set backfill_low: {}", e)))?;
    let _ = folder_repo
        .update_counts(target.id, state.exists, state.unseen)
        .await;
    let _ = ctx.tx.send(SyncEvent::FolderCountsChanged {
        folder_id: target.id,
        total: state.exists,
        unread: state.unseen,
    });
    let _ = ctx.tx.send(SyncEvent::SyncFinished {
        account_id: ctx.account.id,
        folder_id: Some(target.id),
    });
    Ok(())
}

/// Helper trait to peek at `Notify` non-blockingly. Always returns false here
/// because `Notify` does not expose a non-blocking check; this is a placeholder
/// kept so the loop reads naturally and reserves a future enhancement point.
trait NotifyPeek {
    fn notified_now(&self) -> bool;
}

impl NotifyPeek for Notify {
    fn notified_now(&self) -> bool {
        false
    }
}

#[allow(dead_code)]
fn _force_use_unused_imports(
    _: &Address,
    _: &MessageHeaders,
    _: &Flag,
    _: &AccountId,
    _: &MessageId,
) {
    debug!("noop");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &str, role: FolderRole) -> Folder {
        Folder {
            id: FolderId::new(),
            account_id: AccountId::new(),
            path: path.into(),
            name: path.into(),
            role,
            uid_validity: 0,
            uid_next: 0,
            message_count: 0,
            unread_count: 0,
        }
    }

    #[test]
    fn connect_primary_prefers_inbox_role() {
        // Given: folders including Inbox and Sent
        let folders = vec![
            folder("Sent", FolderRole::Sent),
            folder("INBOX", FolderRole::Inbox),
            folder("Archive", FolderRole::Archive),
        ];

        // When: primary folder for connect sync is chosen
        let primary = primary_folder_for_sync(&folders);

        // Then: Inbox is selected (not Sent / first list entry)
        assert_eq!(primary.map(|f| f.path.as_str()), Some("INBOX"));
    }

    #[test]
    fn connect_primary_falls_back_to_first_folder() {
        // Given: no Inbox role among folders
        let folders = vec![
            folder("Sent", FolderRole::Sent),
            folder("Archive", FolderRole::Archive),
        ];

        // When: primary folder for connect sync is chosen
        let primary = primary_folder_for_sync(&folders);

        // Then: the first folder is selected
        assert_eq!(primary.map(|f| f.path.as_str()), Some("Sent"));
    }

    #[test]
    fn connect_primary_empty_list_is_none() {
        // Given: no folders
        let folders: Vec<Folder> = vec![];

        // When: primary folder for connect sync is chosen
        let primary = primary_folder_for_sync(&folders);

        // Then: none
        assert!(primary.is_none());
    }

    #[test]
    fn leftover_gmail_parent_is_not_envelope_synced() {
        // Given: a leftover DB row for Gmail's non-selectable parent
        let f = folder("[Gmail]", FolderRole::Other);

        // When: envelope-sync eligibility is checked
        let ok = should_envelope_sync(&f);

        // Then: SELECT/sync is skipped
        assert!(!ok);
    }

    #[test]
    fn selectable_child_is_envelope_synced() {
        // Given: a normal Gmail child mailbox
        let f = folder("[Gmail]/Spam", FolderRole::Junk);

        // When: envelope-sync eligibility is checked
        let ok = should_envelope_sync(&f);

        // Then: sync is allowed
        assert!(ok);
    }
}
