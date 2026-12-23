//! IMAP operations that run on an already-connected `MailBackend` session.
//!
//! Callers must not `connect` / `disconnect` around these — the account worker
//! owns the single session for the account.

use std::sync::Arc;

use std::time::Instant;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use imt_core::{
    AccountId, Flag, Folder, FolderId, Message, MessageBody, MessageId, SyncEvent, Uid,
};
use imt_net::backend::{EnvelopeFetch, FolderState, MailBackend};
use imt_store::{AccountRepo, Db, FolderRepo, MessageRepo};

use crate::backfill::seed_backfill_cursor_if_needed;
use crate::error::{Result, SyncError};
use crate::purge::apply_uid_purge;
use crate::reconcile::reconcile_page;
use crate::snippet::make_snippet;
use crate::uid_window::{envelope_sync_range, INITIAL_SYNC_UID_WINDOW};

const SNIPPET_MAX: usize = 256;

/// Upsert fetched envelopes (merging flags/headers into existing rows) and emit `MessageAdded`.
pub(crate) async fn upsert_fetched_envelopes(
    msg_repo: &MessageRepo<'_>,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    account_id: AccountId,
    folder_id: FolderId,
    envelopes: Vec<EnvelopeFetch>,
    notify: bool,
) -> Result<()> {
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
            None => {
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
                    snippet,
                    headers: env.headers,
                    flags: env.flags,
                    size: env.size,
                    body: None,
                    has_attachments: env.has_attachments,
                    internal_date: env.internal_date,
                }
            }
        };
        let id = message.id;
        msg_repo.upsert_envelope(&message).await?;
        let _ = tx.send(SyncEvent::MessageAdded {
            folder_id,
            message_id: id,
            notify,
        });
    }
    Ok(())
}

struct FolderSyncFinalization<'a> {
    account: AccountId,
    folder: Folder,
    state: &'a FolderState,
    last_uid_next: u32,
    needs_full_resync: bool,
    need_attachment_scan: bool,
    keep_on_server: bool,
}

async fn finalize_folder_sync<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    params: FolderSyncFinalization<'_>,
) -> Result<()> {
    let FolderSyncFinalization {
        account,
        folder,
        state,
        last_uid_next,
        needs_full_resync,
        need_attachment_scan,
        keep_on_server,
    } = params;
    let folder_id = folder.id;
    let folder_path = folder.path.clone();
    let folder_repo = FolderRepo::new(db.pool());
    let msg_repo = MessageRepo::new(db.pool());
    let updated = Folder {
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
    if state.uid_validity == 0
        || !folder_repo
            .reconcile_is_current(folder_id, state.uid_validity, state.uid_next, state.exists)
            .await?
    {
        let next = reconcile_page(
            backend,
            &msg_repo,
            folder_id,
            &folder_path,
            keep_on_server,
            u32::MAX,
            tx,
        )
        .await?;
        folder_repo
            .record_reconcile(
                folder_id,
                state.uid_validity,
                state.uid_next,
                state.exists,
                next,
            )
            .await?;
    }
    let _ = tx.send(SyncEvent::FolderCountsChanged {
        folder_id,
        total: state.exists,
        unread: state.unseen,
    });
    let _ = tx.send(SyncEvent::SyncFinished {
        account_id: account,
        folder_id: Some(folder_id),
    });
    Ok(())
}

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
    let folder_path = folder.path.clone();
    let mut envelopes_count = 0usize;
    if let Some(range) = envelope_sync_range(
        last_uid_next,
        state.uid_next,
        needs_full_resync,
        need_attachment_scan,
        INITIAL_SYNC_UID_WINDOW,
    ) {
        let envelopes = backend.fetch_envelopes(&folder_path, range).await?;
        envelopes_count = envelopes.len();
        let msg_repo = MessageRepo::new(db.pool());
        upsert_fetched_envelopes(&msg_repo, tx, account, folder_id, envelopes, true).await?;
    }

    finalize_folder_sync(
        db,
        tx,
        backend,
        FolderSyncFinalization {
            account,
            folder,
            state: &state,
            last_uid_next,
            needs_full_resync,
            need_attachment_scan,
            keep_on_server: acc.keep_on_server,
        },
    )
    .await?;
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
    Ok(repo.count_by_folder(folder_id).await?)
}

/// Dispatch one `AccountJob` on the shared session.
pub async fn execute_job<B: MailBackend>(
    db: &Arc<Db>,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    account_id: AccountId,
    job: crate::jobs::AccountJob,
) {
    execute_job_with_waiters(db, tx, backend, account_id, job, |_, _| {}).await;
}

pub(crate) async fn execute_job_with_waiters<B: MailBackend>(
    db: &Db,
    tx: &mpsc::UnboundedSender<SyncEvent>,
    backend: &mut B,
    account_id: AccountId,
    job: crate::jobs::AccountJob,
    join_waiters: impl FnOnce(FolderId, &mut crate::jobs::SyncReplies),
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
        AccountJob::SyncFolder {
            folder_id,
            mut reply,
        } => {
            let result = sync_folder(db, tx, backend, account_id, folder_id).await;
            join_waiters(folder_id, &mut reply);
            reply.send(result);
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
    use tokio::sync::oneshot;

    use imt_net::backend::{EnvelopeFetch, FolderInfo, FolderState, IdleHandle, UidRange};
    use imt_net::error::{NetError, Result as NetResult};

    struct CountingBackend {
        connects: AtomicU32,
        connected: bool,
        fail_uid: Option<u32>,
        folder_state: FolderState,
        existing_uid_probes: std::sync::Mutex<Vec<Vec<u32>>>,
        fail_next_probe: bool,
        absent_uids: Vec<u32>,
        select_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
        operations: Vec<&'static str>,
    }

    impl CountingBackend {
        fn new() -> Self {
            Self {
                connects: AtomicU32::new(0),
                connected: false,
                fail_uid: None,
                folder_state: FolderState {
                    uid_validity: 1,
                    uid_next: 1,
                    exists: 0,
                    unseen: 0,
                },
                existing_uid_probes: std::sync::Mutex::new(Vec::new()),
                fail_next_probe: false,
                absent_uids: Vec::new(),
                select_gate: None,
                operations: Vec::new(),
            }
        }

        fn with_missing_uid(uid: u32) -> Self {
            Self {
                fail_uid: Some(uid),
                ..Self::new()
            }
        }

        fn with_folder_state(state: FolderState) -> Self {
            Self {
                folder_state: state,
                ..Self::new()
            }
        }

        fn connect_count(&self) -> u32 {
            self.connects.load(Ordering::SeqCst)
        }

        fn probed_batches(&self) -> Vec<Vec<u32>> {
            self.existing_uid_probes.lock().unwrap().clone()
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
            self.operations.push("SyncFolder");
            if let Some((started, resume)) = self.select_gate.take() {
                started.send(()).unwrap();
                resume.await.unwrap();
            }
            Ok(self.folder_state)
        }
        async fn fetch_envelopes(
            &mut self,
            _folder: &str,
            _uid_range: UidRange,
        ) -> NetResult<Vec<EnvelopeFetch>> {
            Ok(vec![])
        }
        async fn fetch_body(&mut self, _folder: &str, uid: u32) -> NetResult<MessageBody> {
            self.operations.push("FetchBody");
            assert!(self.connected, "fetch_body without session");
            if self.fail_uid == Some(uid) {
                return Err(NetError::UidNotFound(uid));
            }
            Ok(MessageBody {
                text_plain: Some(format!("body-{uid}")),
                text_html: None,
                attachments: Vec::new(),
            })
        }
        async fn existing_uids(
            &mut self,
            _folder: &str,
            uids: &[u32],
        ) -> NetResult<HashSet<u32>> {
            self.existing_uid_probes.lock().unwrap().push(uids.to_vec());
            if std::mem::take(&mut self.fail_next_probe) {
                return Err(NetError::other("probe interrupted"));
            }
            Ok(uids
                .iter()
                .copied()
                .filter(|&u| self.fail_uid != Some(u) && !self.absent_uids.contains(&u))
                .collect())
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

    async fn seed_db_with_messages(
        uids: &[u32],
    ) -> (std::path::PathBuf, Arc<Db>, AccountId, FolderId, Vec<MessageId>) {
        use chrono::Utc;
        use imt_core::{
            Account, Address, AuthMethod, FolderRole, ImapConfig, MessageHeaders, SmtpConfig, Tls,
        };
        let path = std::env::temp_dir().join(format!(
            "imt-imap-ops-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Db::open(&path).await.unwrap());
        let auth = AuthMethod::Password {
            username: "me@example.com".into(),
        };
        let acc = Account {
            id: AccountId::new(),
            display_name: "Me".into(),
            address: Address::named("Me", "me@example.com"),
            imap: ImapConfig {
                host: "imap".into(),
                port: 993,
                tls: Tls::Implicit,
                auth: auth.clone(),
            },
            smtp: SmtpConfig {
                host: "smtp".into(),
                port: 465,
                tls: Tls::Implicit,
                auth,
            },
            order: 0,
            keep_on_server: true,
        };
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        let folder = Folder {
            id: FolderId::new(),
            account_id: acc.id,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 100,
            message_count: uids.len() as u32,
            unread_count: uids.len() as u32,
        };
        FolderRepo::new(db.pool()).upsert(&folder).await.unwrap();
        let mut ids = Vec::new();
        let repo = MessageRepo::new(db.pool());
        for &uid in uids {
            let msg = Message {
                id: MessageId::new(),
                account_id: acc.id,
                folder_id: folder.id,
                thread_id: None,
                uid: Uid(uid),
                headers: MessageHeaders {
                    rfc_message_id: Some(format!("<{uid}@example.com>")),
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![Address::new("sender@example.com")],
                    to: vec![Address::new("me@example.com")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: format!("msg {uid}"),
                    date: Utc::now(),
                },
                flags: Vec::new(),
                size: 10,
                body: None,
                has_attachments: false,
                snippet: format!("snip {uid}"),
                internal_date: Utc::now(),
            };
            ids.push(msg.id);
            repo.upsert_envelope(&msg).await.unwrap();
        }
        (path, db, acc.id, folder.id, ids)
    }

    #[tokio::test]
    async fn account_never_exceeds_one_session() {
        // Given: one connected session and a seeded DB with a message in INBOX
        let (path, db, acc_id, folder_id, msg_ids) = seed_db_with_messages(&[1]).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = CountingBackend::new();
        backend.connect().await.unwrap();

        // When: FetchBody, SyncFolder, and SetFlag jobs run via execute_job on that session
        let (r1, rx1) = tokio::sync::oneshot::channel();
        execute_job(
            &db,
            &tx,
            &mut backend,
            acc_id,
            crate::jobs::AccountJob::FetchBody {
                message_id: msg_ids[0],
                reply: r1,
            },
        )
        .await;
        let (r2, rx2) = tokio::sync::oneshot::channel();
        execute_job(
            &db,
            &tx,
            &mut backend,
            acc_id,
            crate::jobs::AccountJob::SyncFolder {
                folder_id,
                reply: r2.into(),
            },
        )
        .await;
        let (r3, rx3) = tokio::sync::oneshot::channel();
        execute_job(
            &db,
            &tx,
            &mut backend,
            acc_id,
            crate::jobs::AccountJob::SetFlag {
                message_id: msg_ids[0],
                flag: Flag::Flagged,
                add: true,
                reply: r3,
            },
        )
        .await;

        // Then: all three jobs succeed on the single shared session (connect_count == 1)
        assert_eq!(rx1.await.unwrap().unwrap().text_plain.as_deref(), Some("body-1"));
        assert!(rx2.await.unwrap().is_ok());
        assert!(rx3.await.unwrap().is_ok());
        assert_eq!(backend.connect_count(), 1);
        assert!(backend.connected);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn failed_job_does_not_break_session() {
        // Given: a connected session where UID 99 is missing on the server and UID 1 exists
        let (path, db, acc_id, _folder_id, msg_ids) = seed_db_with_messages(&[99, 1]).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = CountingBackend::with_missing_uid(99);
        backend.connect().await.unwrap();

        // When: FetchBody for missing UID 99 fails, followed by FetchBody for UID 1
        let (r1, rx1) = tokio::sync::oneshot::channel();
        execute_job(
            &db,
            &tx,
            &mut backend,
            acc_id,
            crate::jobs::AccountJob::FetchBody {
                message_id: msg_ids[0],
                reply: r1,
            },
        )
        .await;
        let (r2, rx2) = tokio::sync::oneshot::channel();
        execute_job(
            &db,
            &tx,
            &mut backend,
            acc_id,
            crate::jobs::AccountJob::FetchBody {
                message_id: msg_ids[1],
                reply: r2,
            },
        )
        .await;

        // Then: first job errors cleanly and the second succeeds on the same session
        assert!(rx1.await.unwrap().is_err());
        assert_eq!(rx2.await.unwrap().unwrap().text_plain.as_deref(), Some("body-1"));
        assert_eq!(backend.connect_count(), 1);
        assert!(backend.connected);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn incremental_sync_skips_reconcile_when_folder_state_unchanged() {
        // Given: a synced folder whose server uid_validity, uid_next, and exists are unchanged
        let uids: Vec<u32> = (1..=5).collect();
        let (path, db, acc_id, folder_id, _msg_ids) = seed_db_with_messages(&uids).await;
        FolderRepo::new(db.pool())
            .mark_attachments_scanned(folder_id)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = CountingBackend::with_folder_state(FolderState {
            uid_validity: 1,
            uid_next: 100,
            exists: 5,
            unseen: 5,
        });
        backend.connect().await.unwrap();

        // Establish a successful checkpoint before measuring the unchanged refresh.
        sync_folder(&db, &tx, &mut backend, acc_id, folder_id)
            .await
            .unwrap();
        backend.existing_uid_probes.lock().unwrap().clear();

        // When: incremental sync_folder runs
        sync_folder(&db, &tx, &mut backend, acc_id, folder_id)
            .await
            .unwrap();

        // Then: existing_uids is not called (0 UID probes)
        assert!(
            backend.probed_batches().is_empty(),
            "expected no existing_uids probe when folder state is unchanged"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn reconcile_on_large_folder_probes_only_recent_uid_window() {
        // Given: a folder with more than INITIAL_SYNC_UID_WINDOW (500) local messages and changed exists
        let total = INITIAL_SYNC_UID_WINDOW + 120;
        let uids: Vec<u32> = (1..=total).collect();
        let (path, db, acc_id, folder_id, _msg_ids) = seed_db_with_messages(&uids).await;
        FolderRepo::new(db.pool())
            .mark_attachments_scanned(folder_id)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = CountingBackend::with_folder_state(FolderState {
            uid_validity: 1,
            uid_next: total + 1,
            exists: total - 1, // simulates an expunge so reconcile runs
            unseen: total - 1,
        });
        backend.connect().await.unwrap();

        // When: incremental sync_folder runs
        sync_folder(&db, &tx, &mut backend, acc_id, folder_id)
            .await
            .unwrap();

        // Then: existing_uids probes only the most recent INITIAL_SYNC_UID_WINDOW UIDs
        //       and older local messages outside that window are preserved
        let probes = backend.probed_batches();
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].len(), INITIAL_SYNC_UID_WINDOW as usize);
        assert_eq!(probes[0].last().copied(), Some(121));
        assert_eq!(probes[0].first().copied(), Some(total));
        let remaining = MessageRepo::new(db.pool())
            .list_uid_states(folder_id)
            .await
            .unwrap();
        assert_eq!(remaining.len(), total as usize);
        let _ = std::fs::remove_file(&path);
    }
    struct FolderFixture {
        path: std::path::PathBuf,
        db: Arc<Db>,
        account: AccountId,
        folder: FolderId,
        messages: Vec<MessageId>,
        backend: CountingBackend,
        events: mpsc::UnboundedSender<SyncEvent>,
    }

    impl FolderFixture {
        async fn given_folder(size: u32) -> Self {
            let uids: Vec<_> = (1..=size).collect();
            let (path, db, account, folder, messages) = seed_db_with_messages(&uids).await;
            let (events, _) = mpsc::unbounded_channel();
            let mut backend = CountingBackend::with_folder_state(FolderState {
                uid_validity: 1,
                uid_next: size + 1,
                exists: size,
                unseen: size,
            });
            backend.connect().await.unwrap();
            Self {
                path,
                db,
                account,
                folder,
                messages,
                backend,
                events,
            }
        }

        async fn refresh(&mut self) -> Result<()> {
            sync_folder(
                &self.db,
                &self.events,
                &mut self.backend,
                self.account,
                self.folder,
            )
            .await
        }

        async fn given_failed_expunge_probe() -> Self {
            let mut f = Self::given_folder(2).await;
            f.refresh().await.unwrap();
            f.backend.folder_state.exists -= 1;
            f.backend.absent_uids.push(1);
            f.backend.fail_next_probe = true;
            assert!(f.refresh().await.is_err());
            f
        }

        async fn then_uid_was_purged(&self, uid: u32) {
            assert!(matches!(
                MessageRepo::new(self.db.pool())
                    .get_by_uid(self.folder, Uid(uid))
                    .await,
                Err(imt_store::StoreError::NotFound)
            ));
        }

        async fn given_old_expunge_and_archive() -> Self {
            let mut f = Self::given_folder(INITIAL_SYNC_UID_WINDOW + 2).await;
            let accounts = AccountRepo::new(f.db.pool());
            let mut account = accounts.get(f.account).await.unwrap();
            account.keep_on_server = false;
            accounts.upsert(&account).await.unwrap();
            let body = MessageBody {
                text_plain: Some("archived".into()),
                text_html: None,
                attachments: vec![],
            };
            MessageRepo::new(f.db.pool())
                .set_body(f.messages[1], &body)
                .await
                .unwrap();
            f.backend.absent_uids = vec![1, 2];
            f.refresh().await.unwrap();
            f
        }

        async fn history_page(&mut self) -> Result<()> {
            let (folder, upper) = FolderRepo::new(self.db.pool())
                .next_reconcile_batch(self.account)
                .await?
                .expect("history pending");
            crate::reconcile::reconcile_history(
                &self.db,
                &mut self.backend,
                self.account,
                folder,
                upper,
                &self.events,
            )
            .await
        }

        async fn when_history_retries_after_restart(&mut self) {
            self.backend.fail_next_probe = true;
            assert!(self.history_page().await.is_err());
            self.db = Arc::new(Db::open(&self.path).await.unwrap());
            self.history_page().await.unwrap();
        }

        async fn then_only_archive_survives(&self) {
            self.then_uid_was_purged(1).await;
            let archive = MessageRepo::new(self.db.pool())
                .get(self.messages[1])
                .await
                .unwrap();
            assert_eq!(
                archive.body.unwrap().text_plain.as_deref(),
                Some("archived")
            );
            let pages = self.backend.probed_batches();
            assert_eq!(
                pages[0],
                (3..=INITIAL_SYNC_UID_WINDOW + 2).rev().collect::<Vec<_>>()
            );
            assert_eq!(&pages[1..], &[vec![2, 1], vec![2, 1]]);
            assert!(FolderRepo::new(self.db.pool())
                .next_reconcile_batch(self.account)
                .await
                .unwrap()
                .is_none());
        }

        async fn given_expunge_in_visited_history() -> Self {
            let mut f = Self::given_folder(2 * INITIAL_SYNC_UID_WINDOW + 3).await;
            f.refresh().await.unwrap();
            f.history_page().await.unwrap();
            f.backend.absent_uids.push(500);
            f.backend.folder_state.exists -= 1;
            f.refresh().await.unwrap();
            f
        }

        async fn when_history_finishes_both_passes(&mut self) {
            // Finish below UID 4, then revisit the two historical pages.
            for _ in 0..3 {
                self.history_page().await.unwrap();
            }
            assert!(FolderRepo::new(self.db.pool())
                .next_reconcile_batch(self.account)
                .await
                .unwrap()
                .is_none());
        }

        async fn when_refreshes_and_body_arrive_during_sync(&mut self) {
            use crate::account_task::{run_pending_jobs, AccountTaskCtx};
            use crate::jobs::{enqueue, job_channel, AccountJob, JobKind, JobQueue};

            let (sender, jobs) = job_channel();
            let mut ctx = AccountTaskCtx {
                db: self.db.clone(),
                tx: self.events.clone(),
                cancel: Default::default(),
                account: AccountRepo::new(self.db.pool())
                    .get(self.account)
                    .await
                    .unwrap(),
                jobs,
            };
            let mut pending = JobQueue::new();
            let folder_id = self.folder;
            let make_sync = || {
                let (reply, rx) = oneshot::channel();
                (
                    AccountJob::SyncFolder {
                        folder_id,
                        reply: reply.into(),
                    },
                    rx,
                )
            };
            let (job, first) = make_sync();
            pending.push(JobKind::Background, job);
            let (started, wait_for_start) = oneshot::channel();
            let (resume, wait_for_resume) = oneshot::channel();
            self.backend.select_gate = Some((started, wait_for_resume));
            self.backend.fail_next_probe = true;
            let message_id = self.messages[0];
            let submit = async move {
                wait_for_start.await.unwrap();
                let mut waiters = vec![first];
                for lane in [JobKind::Background, JobKind::User, JobKind::Background] {
                    let (job, reply) = make_sync();
                    enqueue(&sender, lane, job).unwrap();
                    waiters.push(reply);
                }
                let (reply, body) = oneshot::channel();
                enqueue(
                    &sender,
                    JobKind::User,
                    AccountJob::FetchBody { message_id, reply },
                )
                .unwrap();
                for waiter in &mut waiters {
                    assert_eq!(
                        waiter.try_recv().unwrap_err(),
                        oneshot::error::TryRecvError::Empty
                    );
                }
                resume.send(()).unwrap();
                for waiter in waiters {
                    assert!(waiter
                        .await
                        .unwrap()
                        .unwrap_err()
                        .to_string()
                        .contains("probe interrupted"));
                }
                assert_eq!(
                    body.await.unwrap().unwrap().text_plain.as_deref(),
                    Some("body-1")
                );
            };
            tokio::join!(
                run_pending_jobs(&mut ctx, &mut self.backend, &mut pending),
                submit
            );
        }
    }

    impl Drop for FolderFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[tokio::test]
    async fn failed_recent_probe_retries_with_identical_server_state() {
        // Given a changed mailbox whose first expunge probe failed.
        let mut f = FolderFixture::given_failed_expunge_probe().await;
        // When the next refresh sees the same server state.
        f.refresh().await.unwrap();
        // Then the retry removes the vanished message.
        f.then_uid_was_purged(1).await;
    }

    #[tokio::test]
    async fn history_retries_old_expunge_and_preserves_cached_archive() {
        // Given two vanished UIDs outside the recent page, including a downloaded archive.
        let mut f = FolderFixture::given_old_expunge_and_archive().await;
        // When a history probe fails and resumes from the persistent cursor.
        f.when_history_retries_after_restart().await;
        // Then both attempts cover the same bounded page and only the archive survives.
        f.then_only_archive_survives().await;
    }

    #[tokio::test]
    async fn changes_during_history_revisit_already_checked_uids() {
        // Given a server expunge in a previously visited historical page.
        let mut f = FolderFixture::given_expunge_in_visited_history().await;
        // When the worker finishes the current pass and the scheduled repeat.
        f.when_history_finishes_both_passes().await;
        // Then the message removed during the scan disappears locally.
        f.then_uid_was_purged(500).await;
    }

    #[tokio::test]
    async fn active_sync_shares_failure_and_fetch_body_runs_next() {
        // Given a worker with one connected mailbox.
        let mut f = FolderFixture::given_folder(1).await;
        // When manual and periodic requests and FetchBody arrive during a failing sync.
        f.when_refreshes_and_body_arrive_during_sync().await;
        // Then a single sync services every waiter and FetchBody runs next.
        assert_eq!(f.backend.operations, ["SyncFolder", "FetchBody"]);
    }
}
