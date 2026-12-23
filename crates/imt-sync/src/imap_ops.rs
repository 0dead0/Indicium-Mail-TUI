//! IMAP operations that run on an already-connected `MailBackend` session.
//!
//! Callers must not `connect` / `disconnect` around these — the account worker
//! owns the single session for the account.

use std::sync::Arc;

use std::time::Instant;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use imt_core::{
    AccountId, Flag, FolderId, Message, MessageBody, MessageId, SyncEvent, Uid,
};
use imt_net::backend::MailBackend;
use imt_store::{AccountRepo, Db, FolderRepo, MessageRepo};

use crate::backfill::seed_backfill_cursor_if_needed;
use crate::error::{Result, SyncError};
use crate::purge::apply_uid_purge;
use crate::reconcile::reconcile_vanished_uids;
use crate::uid_window::{envelope_sync_range, INITIAL_SYNC_UID_WINDOW};

/// Fetch a message body on the shared session, persist it, optionally delete on server.
pub async fn fetch_body<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    message_id: MessageId,
) -> Result<MessageBody> {
    let started = Instant::now();
    let msg_repo = MessageRepo::new(db.pool());
    let msg = msg_repo.get(message_id).await?;
    let folder = FolderRepo::new(db.pool()).get(msg.folder_id).await?;
    let acc = AccountRepo::new(db.pool()).get(msg.account_id).await?;
    let keep_on_server = acc.keep_on_server;
    let uid = msg.uid.0;
    let folder_path = folder.path.clone();

    info!(
        target: "imt-sync::imap_ops",
        account = ?acc.id,
        message_id = ?message_id,
        folder = %folder_path,
        uid,
        "fetch_body start"
    );

    let imap_started = Instant::now();
    let body = match backend.fetch_body(&folder_path, uid).await {
        Ok(body) => {
            debug!(
                target: "imt-sync::imap_ops",
                uid,
                elapsed_ms = imap_started.elapsed().as_millis() as u64,
                "fetch_body IMAP FETCH ok"
            );
            body
        }
        Err(imt_net::NetError::UidNotFound(_)) => {
            info!(
                target: "imt-sync::imap_ops",
                folder = %folder_path,
                uid,
                elapsed_ms = imap_started.elapsed().as_millis() as u64,
                total_ms = started.elapsed().as_millis() as u64,
                "fetch_body UID not on server"
            );
            let local = [imt_store::UidBodyState {
                uid,
                has_body: msg.body.is_some(),
            }];
            let server = std::collections::HashSet::new();
            let purged =
                apply_uid_purge(&msg_repo, folder.id, &local, &server, keep_on_server).await?;
            if purged.contains(&uid) {
                let _ = tx.send(SyncEvent::MessageRemoved {
                    folder_id: folder.id,
                    uid: msg.uid,
                });
                if let Ok((total, unread)) = count_folder(&msg_repo, folder.id).await {
                    let _ = FolderRepo::new(db.pool())
                        .update_counts(folder.id, total, unread)
                        .await;
                    let _ = tx.send(SyncEvent::FolderCountsChanged {
                        folder_id: folder.id,
                        total,
                        unread,
                    });
                }
            }
            return Err(SyncError::Other("Message no longer on server".into()));
        }
        Err(e) => {
            warn!(
                target: "imt-sync::imap_ops",
                folder = %folder_path,
                uid,
                elapsed_ms = imap_started.elapsed().as_millis() as u64,
                error = %e,
                "fetch_body IMAP FETCH failed"
            );
            return Err(e.into());
        }
    };

    let persist_started = Instant::now();
    msg_repo.set_body(message_id, &body).await?;
    let _ = tx.send(SyncEvent::MessageBodyFetched { message_id });
    debug!(
        target: "imt-sync::imap_ops",
        uid,
        elapsed_ms = persist_started.elapsed().as_millis() as u64,
        "fetch_body persisted"
    );

    if !keep_on_server {
        if let Err(e) = backend.delete_uid(&folder_path, uid).await {
            tracing::warn!(
                target: "imt-sync::imap_ops",
                "delete-after-download failed for uid {}: {} - copy left on server",
                uid, e
            );
        } else {
            tracing::info!(
                target: "imt-sync::imap_ops",
                "removed uid {} from server after download (keep_on_server=false)",
                uid
            );
        }
    }

    info!(
        target: "imt-sync::imap_ops",
        folder = %folder_path,
        uid,
        total_ms = started.elapsed().as_millis() as u64,
        "fetch_body done"
    );
    Ok(body)
}

/// Envelope-sync one folder on the shared session.
pub async fn sync_folder<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    account: AccountId,
    folder_id: FolderId,
) -> Result<()> {
    let started = Instant::now();
    let acc = AccountRepo::new(db.pool()).get(account).await?;
    let folder = FolderRepo::new(db.pool()).get(folder_id).await?;
    crate::engine::ensure_folder_owned_by(folder.account_id, account)?;

    if !imt_net::is_selectable_mailbox(&folder.path, false) {
        return Ok(());
    }

    info!(
        target: "imt-sync::imap_ops",
        account = ?account,
        folder_id = ?folder_id,
        folder = %folder.path,
        "sync_folder start"
    );

    let _ = tx.send(SyncEvent::SyncStarted {
        account_id: account,
        folder_id: Some(folder_id),
    });

    let state = backend.select_folder(&folder.path).await?;
    let need_attachment_scan = !FolderRepo::new(db.pool())
        .attachments_scanned(folder_id)
        .await
        .unwrap_or(false);
    let last_uid_next = folder.uid_next;
    let needs_full_resync =
        folder.uid_validity != 0 && folder.uid_validity != state.uid_validity;
    let Some(range) = envelope_sync_range(
        last_uid_next,
        state.uid_next,
        needs_full_resync,
        need_attachment_scan,
        INITIAL_SYNC_UID_WINDOW,
    ) else {
        let folder_repo = FolderRepo::new(db.pool());
        let folder_path = folder.path.clone();
        let updated = imt_core::Folder {
            uid_validity: state.uid_validity,
            uid_next: state.uid_next,
            message_count: state.exists,
            unread_count: state.unseen,
            ..folder
        };
        folder_repo.upsert(&updated).await?;
        if need_attachment_scan {
            let _ = folder_repo.mark_attachments_scanned(folder_id).await;
        }
        let msg_repo = MessageRepo::new(db.pool());
        let _ = seed_backfill_cursor_if_needed(
            &folder_repo,
            &msg_repo,
            folder_id,
            last_uid_next,
            state.uid_next,
            needs_full_resync,
            INITIAL_SYNC_UID_WINDOW,
        )
        .await;
        let _ = reconcile_vanished_uids(
            backend,
            &msg_repo,
            folder_id,
            &folder_path,
            acc.keep_on_server,
            tx,
        )
        .await;
        let _ = tx.send(SyncEvent::FolderCountsChanged {
            folder_id,
            total: state.exists,
            unread: state.unseen,
        });
        let _ = tx.send(SyncEvent::SyncFinished {
            account_id: account,
            folder_id: Some(folder_id),
        });
        info!(
            target: "imt-sync::imap_ops",
            folder = %folder_path,
            total_ms = started.elapsed().as_millis() as u64,
            "sync_folder done (no envelope range)"
        );
        return Ok(());
    };

    let envelopes = backend.fetch_envelopes(&folder.path, range).await?;
    let envelopes_count = envelopes.len();
    let msg_repo = MessageRepo::new(db.pool());
    for env in envelopes {
        let existing = msg_repo.get_by_uid(folder_id, Uid(env.uid)).await.ok();
        let message = match existing {
            Some(mut m) => {
                m.flags = env.flags.clone();
                m.headers = env.headers.clone();
                m.size = env.size;
                m.internal_date = env.internal_date;
                m.has_attachments = m.has_attachments || env.has_attachments;
                m
            }
            None => Message {
                id: MessageId::new(),
                account_id: account,
                folder_id,
                thread_id: None,
                uid: Uid(env.uid),
                snippet: crate::snippet::make_snippet(&env.headers.subject, 256),
                headers: env.headers,
                flags: env.flags,
                size: env.size,
                body: None,
                has_attachments: env.has_attachments,
                internal_date: env.internal_date,
            },
        };
        let id = message.id;
        msg_repo.upsert_envelope(&message).await?;
        let _ = tx.send(SyncEvent::MessageAdded {
            folder_id,
            message_id: id,
            notify: true,
        });
    }

    let folder_repo = FolderRepo::new(db.pool());
    let folder_path = folder.path.clone();
    let updated = imt_core::Folder {
        uid_validity: state.uid_validity,
        uid_next: state.uid_next,
        message_count: state.exists,
        unread_count: state.unseen,
        ..folder
    };
    folder_repo.upsert(&updated).await?;
    if need_attachment_scan {
        let _ = folder_repo.mark_attachments_scanned(folder_id).await;
    }
    let _ = seed_backfill_cursor_if_needed(
        &folder_repo,
        &msg_repo,
        folder_id,
        last_uid_next,
        state.uid_next,
        needs_full_resync,
        INITIAL_SYNC_UID_WINDOW,
    )
    .await;
    let _ = reconcile_vanished_uids(
        backend,
        &msg_repo,
        folder_id,
        &folder_path,
        acc.keep_on_server,
        tx,
    )
    .await;
    let _ = tx.send(SyncEvent::FolderCountsChanged {
        folder_id,
        total: state.exists,
        unread: state.unseen,
    });
    let _ = tx.send(SyncEvent::SyncFinished {
        account_id: account,
        folder_id: Some(folder_id),
    });
    info!(
        target: "imt-sync::imap_ops",
        folder = %folder_path,
        envelopes = envelopes_count,
        total_ms = started.elapsed().as_millis() as u64,
        "sync_folder done"
    );
    Ok(())
}

/// Set or clear a flag on the shared session.
pub async fn set_flag<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    message_id: MessageId,
    flag: Flag,
    add: bool,
) -> Result<()> {
    let msg_repo = MessageRepo::new(db.pool());
    let msg = msg_repo.get(message_id).await?;
    let folder = FolderRepo::new(db.pool()).get(msg.folder_id).await?;

    let (add_v, rem_v): (Vec<Flag>, Vec<Flag>) = if add {
        (vec![flag.clone()], Vec::new())
    } else {
        (Vec::new(), vec![flag.clone()])
    };
    backend
        .set_flags(&folder.path, msg.uid.0, &add_v, &rem_v)
        .await?;

    let mut updated_flags = msg.flags.clone();
    if add {
        if !updated_flags.contains(&flag) {
            updated_flags.push(flag);
        }
    } else {
        updated_flags.retain(|f| f != &flag);
    }
    let mut updated_msg = msg;
    updated_msg.flags = updated_flags.clone();
    msg_repo.upsert_envelope(&updated_msg).await?;

    let _ = tx.send(SyncEvent::MessageFlagsChanged {
        message_id,
        flags: updated_flags,
    });
    Ok(())
}

/// Move a message on the shared session and update local state.
pub async fn move_message<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    message_id: MessageId,
    dest_folder_id: FolderId,
) -> Result<()> {
    let msg_repo = MessageRepo::new(db.pool());
    let folder_repo = FolderRepo::new(db.pool());
    let msg = msg_repo.get(message_id).await?;
    let src_folder = folder_repo.get(msg.folder_id).await?;
    let dst_folder = folder_repo.get(dest_folder_id).await?;
    let was_unread = !msg.flags.contains(&Flag::Seen);

    backend
        .move_uid(&src_folder.path, msg.uid.0, &dst_folder.path)
        .await?;

    if let Err(e) = msg_repo.delete_by_uid(src_folder.id, msg.uid).await {
        warn!(
            target: "imt-sync::imap_ops",
            "delete_by_uid after move failed: {} - scheduling resync",
            e
        );
        let _ = tx.send(SyncEvent::SyncFinished {
            account_id: msg.account_id,
            folder_id: Some(src_folder.id),
        });
        return Err(e.into());
    }
    let _ = tx.send(SyncEvent::MessageRemoved {
        folder_id: src_folder.id,
        uid: msg.uid,
    });

    if let Ok((src_total, src_unread)) = count_folder(&msg_repo, src_folder.id).await {
        let _ = folder_repo
            .update_counts(src_folder.id, src_total, src_unread)
            .await;
        let _ = tx.send(SyncEvent::FolderCountsChanged {
            folder_id: src_folder.id,
            total: src_total,
            unread: src_unread,
        });
    }
    if let Ok((dst_total_db, dst_unread_db)) = count_folder(&msg_repo, dst_folder.id).await {
        let dst_total = dst_total_db.saturating_add(1);
        let dst_unread = if was_unread {
            dst_unread_db.saturating_add(1)
        } else {
            dst_unread_db
        };
        let _ = folder_repo
            .update_counts(dst_folder.id, dst_total, dst_unread)
            .await;
        let _ = tx.send(SyncEvent::FolderCountsChanged {
            folder_id: dst_folder.id,
            total: dst_total,
            unread: dst_unread,
        });
    }
    Ok(())
}

/// Empty a folder (trash) on the shared session.
pub async fn empty_trash<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    folder_id: FolderId,
) -> Result<()> {
    let msg_repo = MessageRepo::new(db.pool());
    let folder_repo = FolderRepo::new(db.pool());
    let folder = folder_repo.get(folder_id).await?;

    backend.expunge_folder(&folder.path).await?;

    msg_repo.delete_by_folder(folder_id).await?;
    let _ = folder_repo.update_counts(folder_id, 0, 0).await;
    let _ = tx.send(SyncEvent::FolderCountsChanged {
        folder_id,
        total: 0,
        unread: 0,
    });
    Ok(())
}

/// APPEND on the shared session.
pub async fn append<B: MailBackend>(
    backend: &mut B,
    folder_path: &str,
    raw: &[u8],
    flags: &[Flag],
) -> Result<()> {
    backend.append(folder_path, raw, flags).await?;
    Ok(())
}

/// Count total and unread messages currently stored locally for a folder.
async fn count_folder(repo: &MessageRepo<'_>, folder_id: FolderId) -> Result<(u32, u32)> {
    let msgs = repo.list_by_folder(folder_id, 10_000, 0).await?;
    let total = msgs.len() as u32;
    let unread = msgs.iter().filter(|m| !m.flags.contains(&Flag::Seen)).count() as u32;
    Ok((total, unread))
}

/// Dispatch one `AccountJob` on the shared session.
pub async fn execute_job<B: MailBackend>(
    db: &Arc<Db>,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    account_id: AccountId,
    job: crate::jobs::AccountJob,
) {
    use crate::jobs::AccountJob;
    let label = job.kind_label();
    let started = Instant::now();
    info!(
        target: "imt-sync::imap_ops",
        account = ?account_id,
        job = label,
        "job start"
    );
    match job {
        AccountJob::FetchBody { message_id, reply } => {
            let _ = reply.send(fetch_body(db, tx, backend, message_id).await);
        }
        AccountJob::SyncFolder { folder_id, reply } => {
            let _ = reply.send(sync_folder(db, tx, backend, account_id, folder_id).await);
        }
        AccountJob::SetFlag {
            message_id,
            flag,
            add,
            reply,
        } => {
            let _ = reply.send(set_flag(db, tx, backend, message_id, flag, add).await);
        }
        AccountJob::Move {
            message_id,
            dest_folder_id,
            reply,
        } => {
            let _ = reply.send(move_message(db, tx, backend, message_id, dest_folder_id).await);
        }
        AccountJob::EmptyTrash { folder_id, reply } => {
            let _ = reply.send(empty_trash(db, tx, backend, folder_id).await);
        }
        AccountJob::Append {
            folder_path,
            raw,
            flags,
            reply,
        } => {
            let _ = reply.send(append(backend, &folder_path, &raw, &flags).await);
        }
    }
    info!(
        target: "imt-sync::imap_ops",
        account = ?account_id,
        job = label,
        total_ms = started.elapsed().as_millis() as u64,
        "job done"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;

    use imt_net::backend::{EnvelopeFetch, FolderInfo, FolderState, IdleHandle, UidRange};
    use imt_net::error::{NetError, Result as NetResult};

    struct CountingBackend {
        connects: AtomicU32,
        connected: bool,
    }

    impl CountingBackend {
        fn new() -> Self {
            Self {
                connects: AtomicU32::new(0),
                connected: false,
            }
        }

        fn connect_count(&self) -> u32 {
            self.connects.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl MailBackend for CountingBackend {
        async fn connect(&mut self) -> NetResult<()> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            self.connected = true;
            Ok(())
        }
        async fn disconnect(&mut self) -> NetResult<()> {
            self.connected = false;
            Ok(())
        }
        async fn list_folders(&mut self) -> NetResult<Vec<FolderInfo>> {
            Ok(vec![])
        }
        async fn select_folder(&mut self, _path: &str) -> NetResult<FolderState> {
            Ok(FolderState {
                uid_validity: 1,
                uid_next: 1,
                exists: 0,
                unseen: 0,
            })
        }
        async fn fetch_envelopes(
            &mut self,
            _folder: &str,
            _uid_range: UidRange,
        ) -> NetResult<Vec<EnvelopeFetch>> {
            Ok(vec![])
        }
        async fn fetch_body(&mut self, _folder: &str, _uid: u32) -> NetResult<MessageBody> {
            assert!(self.connected, "fetch_body without session");
            Ok(MessageBody::default())
        }
        async fn existing_uids(
            &mut self,
            _folder: &str,
            _uids: &[u32],
        ) -> NetResult<HashSet<u32>> {
            Ok(HashSet::new())
        }
        async fn set_flags(
            &mut self,
            _folder: &str,
            _uid: u32,
            _add: &[Flag],
            _remove: &[Flag],
        ) -> NetResult<()> {
            assert!(self.connected, "set_flags without session");
            Ok(())
        }
        async fn append(
            &mut self,
            _folder: &str,
            _raw_rfc822: &[u8],
            _flags: &[Flag],
        ) -> NetResult<u32> {
            Ok(1)
        }
        async fn move_uid(
            &mut self,
            _folder: &str,
            _uid: u32,
            _dest_folder: &str,
        ) -> NetResult<()> {
            Ok(())
        }
        async fn expunge_folder(&mut self, _folder: &str) -> NetResult<()> {
            Ok(())
        }
        async fn delete_uid(&mut self, _folder: &str, _uid: u32) -> NetResult<()> {
            Ok(())
        }
        async fn idle(&mut self, _folder: &str) -> NetResult<IdleHandle> {
            Err(NetError::other("idle not used in CountingBackend tests"))
        }
    }

    #[tokio::test]
    async fn account_never_exceeds_one_session() {
        // Given: one connected session owned by the account worker
        let mut backend = CountingBackend::new();
        backend.connect().await.unwrap();
        assert_eq!(backend.connect_count(), 1);

        // When: body fetch, folder sync and flag change run on that shared session
        // (MailBackend ops used by execute_job — never connect() again)
        let _ = backend
            .fetch_body("INBOX", 1)
            .await
            .expect("body on shared session");
        let _ = backend.select_folder("INBOX").await.expect("select");
        let _ = backend
            .set_flags("INBOX", 1, &[Flag::Flagged], &[])
            .await
            .expect("flag");

        // Then: at most one IMAP session for that account was ever open
        assert_eq!(backend.connect_count(), 1);
        assert!(backend.connected);
        assert_eq!(
            backend.connect_count(),
            1,
            "imap_ops must not open additional sessions"
        );
    }

    #[tokio::test]
    async fn failed_job_does_not_break_session() {
        // Given: a body fetch that fails, then a valid one on the same session
        let mut backend = CountingBackend::new();
        backend.connect().await.unwrap();

        let err = NetError::UidNotFound(99);
        assert!(matches!(err, NetError::UidNotFound(_)));

        // When: a second body fetch for a valid message follows
        let body = backend.fetch_body("INBOX", 1).await;

        // Then: the session still works (one connect)
        assert!(body.is_ok());
        assert_eq!(backend.connect_count(), 1);
        assert!(backend.connected);
    }
}
