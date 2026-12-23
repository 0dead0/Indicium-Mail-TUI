//! Public sync engine: owns per-account workers and exposes commands.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::warn;

use imt_core::{
    Account, AccountId, Draft, Flag, FolderId, FolderRole, MessageBody, MessageId, SyncEvent,
};
use imt_net::smtp::{BuildDraft, DraftAttachmentRef};
use imt_net::{build_rfc822, SmtpSender};
use imt_store::{secrets, AccountRepo, Db, DraftRepo, FolderRepo, MessageRepo};

use crate::account_task::{run as run_account_task, AccountTaskCtx};
use crate::error::{Result, SyncError};
use crate::jobs::{self, job_channel, AccountJob, JobKind, JobSender};
use crate::password::{delete_all, smtp_provider_for, store_password};

/// OAuth2 code exchange info passed to `add_account` when setting up a new
/// OAuth2 account. The engine exchanges the authorization code for tokens and
/// stores them in the secrets store.
pub struct OAuthExchange {
    pub client_id: String,
    pub client_secret: String,
    pub code: String,
    pub verifier: String,
    pub redirect_uri: String,
}

/// Handle for a running per-account worker.
struct AccountTask {
    cancel: Arc<Notify>,
    handle: JoinHandle<()>,
    /// Submit IMAP work onto the worker's single session.
    jobs: JobSender,
}

/// Result of a user-triggered folder sync that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFolderOutcome {
    /// Folder was enqueued/synced on the account worker.
    Synced,
    /// Path is not a selectable mailbox (e.g. bare `[Gmail]`); no IMAP work.
    SkippedNonSelectable,
}

/// Sync engine: owns DB, event channel, and per-account worker tasks.
pub struct SyncEngine {
    db: Arc<Db>,
    tx: mpsc::UnboundedSender<SyncEvent>,
    tasks: Arc<Mutex<HashMap<AccountId, AccountTask>>>,
}

impl SyncEngine {
    /// Construct a new engine and return it together with the event receiver.
    pub fn new(db: Arc<Db>) -> (Self, mpsc::UnboundedReceiver<SyncEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let engine = Self {
            db,
            tx,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        };
        (engine, rx)
    }

    /// Persist a new account. For password accounts, stores the password in secrets.
    /// For OAuth2 accounts, exchanges the authorization code for tokens and stores them.
    pub async fn add_account(
        &self,
        account: Account,
        password: String,
        oauth_exchange: Option<OAuthExchange>,
    ) -> Result<()> {
        AccountRepo::new(self.db.pool()).upsert(&account).await?;
        if let Some(ex) = oauth_exchange {
            let provider = imt_net::OAuthProvider::from_imap_host(&account.imap.host)
                .unwrap_or(imt_net::OAuthProvider::Google);
            let client_secret = if ex.client_secret.is_empty() { None } else { Some(ex.client_secret.clone()) };
            let flow = imt_net::OAuthFlow::new(provider, ex.client_id.clone(), client_secret.clone());
            let verifier = imt_net::PkceVerifier(ex.verifier);
            let tokens = flow.exchange_code(&ex.code, verifier, &ex.redirect_uri).await
                .map_err(|e| crate::error::SyncError::Other(format!("OAuth2 code exchange: {e}")))?;
            secrets::store(account.id, "oauth_access_token", &tokens.access_token);
            secrets::store(account.id, "oauth_access_expiry", &tokens.expires_at.timestamp().to_string());
            if let Some(rt) = &tokens.refresh_token {
                secrets::store(account.id, "oauth_refresh_token", rt);
            }
            if let Some(cs) = &client_secret {
                secrets::store(account.id, "oauth_client_secret", cs);
            }
        } else {
            store_password(account.id, &password);
        }
        self.spawn_task(account).await;
        Ok(())
    }

    /// Update an existing account. If `password` is `Some`, the new value
    /// is stored in the keyring/file. Restarts the per-account worker.
    pub async fn update_account(&self, account: Account, password: Option<String>) -> Result<()> {
        AccountRepo::new(self.db.pool()).upsert(&account).await?;
        if let Some(p) = password {
            secrets::store(account.id, "imap_password", &p);
            secrets::store(account.id, "smtp_password", &p);
        }
        if let Some(prev) = self.tasks.lock().await.remove(&account.id) {
            prev.cancel.notify_waiters();
            let _ = prev.handle.await;
        }
        self.spawn_task(account).await;
        Ok(())
    }

    /// Cancel an account's worker (if any), delete its row from the store, and clear secrets.
    pub async fn remove_account(&self, id: AccountId) -> Result<()> {
        if let Some(task) = self.tasks.lock().await.remove(&id) {
            task.cancel.notify_waiters();
            let _ = task.handle.await;
        }
        delete_all(id);
        AccountRepo::new(self.db.pool()).delete(id).await?;
        Ok(())
    }

    /// Trigger an explicit one-shot sync for `(account, folder)`.
    pub async fn sync_folder(
        &self,
        account: AccountId,
        folder_id: FolderId,
    ) -> Result<SyncFolderOutcome> {
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        ensure_folder_owned_by(folder.account_id, account)?;
        if !imt_net::is_selectable_mailbox(&folder.path, false) {
            return Ok(SyncFolderOutcome::SkippedNonSelectable);
        }
        let jobs = self.job_tx(account).await?;
        jobs::submit(&jobs, JobKind::User, |reply| AccountJob::SyncFolder {
            folder_id,
            reply,
        })
        .await?;
        Ok(SyncFolderOutcome::Synced)
    }

    /// Background folder sync (auto-refresh); yields to user jobs.
    pub async fn sync_folder_background(
        &self,
        account: AccountId,
        folder_id: FolderId,
    ) -> Result<()> {
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        ensure_folder_owned_by(folder.account_id, account)?;
        if !imt_net::is_selectable_mailbox(&folder.path, false) {
            return Ok(());
        }
        let jobs = self.job_tx(account).await?;
        jobs::submit(&jobs, JobKind::Background, |reply| AccountJob::SyncFolder {
            folder_id,
            reply,
        })
        .await
    }

    /// Enqueue a user folder sync without waiting for IMAP to finish.
    pub async fn enqueue_sync_folder(
        &self,
        account: AccountId,
        folder_id: FolderId,
    ) -> Result<(SyncFolderOutcome, Option<tokio::sync::oneshot::Receiver<Result<()>>>)> {
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        ensure_folder_owned_by(folder.account_id, account)?;
        if !imt_net::is_selectable_mailbox(&folder.path, false) {
            return Ok((SyncFolderOutcome::SkippedNonSelectable, None));
        }
        let jobs = self.job_tx(account).await?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        jobs::enqueue(
            &jobs,
            JobKind::User,
            AccountJob::SyncFolder {
                folder_id,
                reply: reply_tx,
            },
        )?;
        Ok((SyncFolderOutcome::Synced, Some(reply_rx)))
    }

    /// Enqueue a background folder sync without waiting for IMAP to finish.
    /// Errors from the eventual job are returned on the oneshot.
    pub async fn enqueue_sync_folder_background(
        &self,
        account: AccountId,
        folder_id: FolderId,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<()>>> {
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        ensure_folder_owned_by(folder.account_id, account)?;
        if !imt_net::is_selectable_mailbox(&folder.path, false) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(Ok(()));
            return Ok(rx);
        }
        let jobs = self.job_tx(account).await?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        jobs::enqueue(
            &jobs,
            JobKind::Background,
            AccountJob::SyncFolder {
                folder_id,
                reply: reply_tx,
            },
        )?;
        Ok(reply_rx)
    }

    /// Fetch the body for `message_id`, persist it, and return it.
    pub async fn fetch_body(&self, message_id: MessageId) -> Result<MessageBody> {
        let msg = MessageRepo::new(self.db.pool()).get(message_id).await?;
        let jobs = self.job_tx(msg.account_id).await?;
        jobs::submit(&jobs, JobKind::User, |reply| AccountJob::FetchBody {
            message_id,
            reply,
        })
        .await
    }

    /// Send a draft via SMTP, append a copy to the account's Sent folder, and mark it sent.
    pub async fn send(&self, draft: &Draft) -> Result<()> {
        let acc = AccountRepo::new(self.db.pool())
            .get(draft.account_id)
            .await?;

        let attachments = load_attachments(&draft.attachments).await?;
        let in_reply_to_header = match draft.in_reply_to {
            Some(mid) => MessageRepo::new(self.db.pool())
                .get(mid)
                .await
                .ok()
                .and_then(|m| m.headers.rfc_message_id),
            None => None,
        };
        let references: Vec<String> = match draft.in_reply_to {
            Some(mid) => MessageRepo::new(self.db.pool())
                .get(mid)
                .await
                .ok()
                .map(|m| {
                    let mut r = m.headers.references.clone();
                    if let Some(rid) = m.headers.rfc_message_id.clone() {
                        if !r.contains(&rid) {
                            r.push(rid);
                        }
                    }
                    r
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };

        let build = BuildDraft {
            from: draft.from.clone(),
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            subject: draft.subject.clone(),
            body_text: draft.body_text.clone(),
            attachments,
            in_reply_to: in_reply_to_header,
            references,
        };
        let raw = build_rfc822(&build)?;

        let smtp = SmtpSender::new(acc.clone(), smtp_provider_for(&acc));
        smtp.send(&draft.from, &draft.to, &draft.cc, &draft.bcc, &raw)
            .await?;

        let sent_folder = find_sent_folder(&self.db, acc.id).await;
        if let Some(sent) = sent_folder {
            match self.job_tx(acc.id).await {
                Ok(jobs) => {
                    if let Err(e) = jobs::submit(&jobs, JobKind::User, |reply| AccountJob::Append {
                        folder_path: sent.path.clone(),
                        raw: raw.clone(),
                        flags: vec![Flag::Seen],
                        reply,
                    })
                    .await
                    {
                        warn!(target: "imt-sync::engine", "append to Sent failed: {}", e);
                    } else {
                        let _ = self.tx.send(SyncEvent::SyncStarted {
                            account_id: acc.id,
                            folder_id: Some(sent.id),
                        });
                    }
                }
                Err(e) => warn!(target: "imt-sync::engine", "append connect failed: {}", e),
            }
        }

        DraftRepo::new(self.db.pool()).delete(draft.id).await?;
        Ok(())
    }

    /// Move a message to another folder. Persists the move locally as well.
    pub async fn move_message(&self, message_id: MessageId, dest_folder_id: FolderId) -> Result<()> {
        let msg = MessageRepo::new(self.db.pool()).get(message_id).await?;
        let jobs = self.job_tx(msg.account_id).await?;
        jobs::submit(&jobs, JobKind::User, |reply| AccountJob::Move {
            message_id,
            dest_folder_id,
            reply,
        })
        .await
    }

    /// Hard-delete every message in `folder` by issuing IMAP `STORE \Deleted`
    /// for all UIDs and EXPUNGE-ing. Clears local state too. Intended for the
    /// Trash folder; the caller is responsible for that policy.
    pub async fn empty_trash(&self, folder_id: FolderId) -> Result<()> {
        let folder = FolderRepo::new(self.db.pool()).get(folder_id).await?;
        let jobs = self.job_tx(folder.account_id).await?;
        jobs::submit(&jobs, JobKind::User, |reply| AccountJob::EmptyTrash {
            folder_id,
            reply,
        })
        .await
    }

    /// Set or clear a flag on a message. Contacts the IMAP server, updates the
    /// DB, and emits `MessageFlagsChanged` so the snapshot reflects the change.
    pub async fn set_flag(&self, message_id: MessageId, flag: Flag, add: bool) -> Result<()> {
        let msg = MessageRepo::new(self.db.pool()).get(message_id).await?;
        let jobs = self.job_tx(msg.account_id).await?;
        jobs::submit(&jobs, JobKind::User, |reply| AccountJob::SetFlag {
            message_id,
            flag,
            add,
            reply,
        })
        .await
    }

    /// Build the RFC 822 for a draft and APPEND it to the account's Drafts folder.
    pub async fn save_draft_to_imap(&self, draft: &Draft) -> Result<()> {
        let acc = AccountRepo::new(self.db.pool()).get(draft.account_id).await?;
        let attachments = load_attachments(&draft.attachments).await?;
        let build = BuildDraft {
            from: draft.from.clone(),
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            subject: draft.subject.clone(),
            body_text: draft.body_text.clone(),
            attachments,
            in_reply_to: None,
            references: Vec::new(),
        };
        let raw = build_rfc822(&build)?;

        let folders = FolderRepo::new(self.db.pool()).list_by_account(acc.id).await?;
        let drafts_folder = folders.iter()
            .find(|f| f.role == FolderRole::Drafts)
            .or_else(|| folders.iter().find(|f| f.path.eq_ignore_ascii_case("Drafts")));

        if let Some(folder) = drafts_folder {
            match self.job_tx(acc.id).await {
                Ok(jobs) => {
                    if let Err(e) = jobs::submit(&jobs, JobKind::User, |reply| AccountJob::Append {
                        folder_path: folder.path.clone(),
                        raw,
                        flags: vec![Flag::Seen],
                        reply,
                    })
                    .await
                    {
                        warn!(target: "imt-sync::engine", "append to Drafts failed: {}", e);
                    } else {
                        let _ = self.tx.send(SyncEvent::SyncStarted {
                            account_id: acc.id,
                            folder_id: Some(folder.id),
                        });
                    }
                }
                Err(e) => warn!(target: "imt-sync::engine", "draft append connect failed: {}", e),
            }
        }
        Ok(())
    }

    /// Cancel every running worker and wait for them to exit.
    pub async fn shutdown(&self) -> Result<()> {
        let mut tasks = self.tasks.lock().await;
        for (_, t) in tasks.drain() {
            t.cancel.notify_waiters();
            let _ = t.handle.await;
        }
        Ok(())
    }

    async fn job_tx(&self, account: AccountId) -> Result<JobSender> {
        let tasks = self.tasks.lock().await;
        tasks
            .get(&account)
            .map(|t| t.jobs.clone())
            .ok_or_else(|| SyncError::Other("account worker not running".into()))
    }

    async fn spawn_task(&self, account: Account) {
        let cancel = Arc::new(Notify::new());
        let (jobs_tx, jobs_rx) = job_channel();
        let ctx = AccountTaskCtx {
            db: Arc::clone(&self.db),
            tx: self.tx.clone(),
            cancel: Arc::clone(&cancel),
            account: account.clone(),
            jobs: jobs_rx,
        };
        let id = account.id;
        let handle = tokio::spawn(async move { run_account_task(ctx).await });
        let mut tasks = self.tasks.lock().await;
        if let Some(prev) = tasks.insert(
            id,
            AccountTask {
                cancel: Arc::clone(&cancel),
                handle,
                jobs: jobs_tx,
            },
        ) {
            prev.cancel.notify_waiters();
            let _ = prev.handle.await;
        }
    }

    /// Test helper: register a job sender without starting a real IMAP worker.
    #[cfg(test)]
    pub async fn test_register_job_sender(
        &self,
        account: AccountId,
        jobs: crate::jobs::JobSender,
    ) {
        let cancel = Arc::new(Notify::new());
        let handle = tokio::spawn(async {});
        self.tasks.lock().await.insert(
            account,
            AccountTask {
                cancel,
                handle,
                jobs,
            },
        );
    }
}

async fn load_attachments(
    drafts: &[imt_core::draft::DraftAttachment],
) -> Result<Vec<DraftAttachmentRef>> {
    let mut out = Vec::with_capacity(drafts.len());
    for a in drafts {
        let bytes = tokio::fs::read(&a.path)
            .await
            .map_err(|e| SyncError::Other(format!("read attachment {}: {}", a.filename, e)))?;
        out.push(DraftAttachmentRef {
            filename: a.filename.clone(),
            mime: a.mime_type.clone(),
            bytes,
        });
    }
    Ok(out)
}

async fn find_sent_folder(db: &Db, account_id: AccountId) -> Option<imt_core::Folder> {
    let repo = FolderRepo::new(db.pool());
    let folders = repo.list_by_account(account_id).await.ok()?;
    folders
        .iter()
        .find(|f| f.role == FolderRole::Sent)
        .or_else(|| {
            folders
                .iter()
                .find(|f| f.path.eq_ignore_ascii_case("Sent") || f.path.contains("Sent"))
        })
        .cloned()
}


/// Reject sync when the folder row is not owned by the given account.
pub(crate) fn ensure_folder_owned_by(folder_account: AccountId, account: AccountId) -> Result<()> {
    if folder_account != account {
        return Err(SyncError::Other(
            "folder_id does not belong to account_id".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod ownership_tests {
    use super::*;

    #[test]
    fn ensure_folder_owned_by_allows_matching_account() {
        // Given: folder account equals the requested account
        let account = AccountId::new();

        // When: ownership is checked
        let result = ensure_folder_owned_by(account, account);

        // Then: sync may proceed
        assert!(result.is_ok());
    }

    #[test]
    fn ensure_folder_owned_by_rejects_other_account() {
        // Given: folder belongs to a different account
        let account = AccountId::new();
        let other = AccountId::new();

        // When: ownership is checked
        let err = ensure_folder_owned_by(other, account).expect_err("mismatch");

        // Then: clear ownership error, no sync path opened by caller
        assert!(
            err.to_string().contains("does not belong"),
            "got: {err}"
        );
    }

    #[test]
    fn non_selectable_path_maps_to_skipped_outcome() {
        // Given: bare [Gmail] hierarchy prefix
        let path = "[Gmail]";

        // When: selectable gate is applied (same as sync_folder)
        let outcome = if !imt_net::is_selectable_mailbox(path, false) {
            SyncFolderOutcome::SkippedNonSelectable
        } else {
            SyncFolderOutcome::Synced
        };

        // Then: MCP/engine callers see skip, not a fake sync
        assert_eq!(outcome, SyncFolderOutcome::SkippedNonSelectable);
    }

    #[tokio::test]
    async fn body_fetch_while_idle_reuses_account_session() {
        // Given: an account worker job channel (the only IMAP session owner)
        use chrono::Utc;
        use imt_core::{
            Address, AuthMethod, Folder, FolderRole, ImapConfig, Message, MessageHeaders,
            SmtpConfig, Tls, Uid,
        };
        use imt_store::{AccountRepo, FolderRepo, MessageRepo};

        let path = std::env::temp_dir().join(format!(
            "imt-engine-fetch-job-{}.sqlite3",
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
        let fld = Folder {
            id: FolderId::new(),
            account_id: acc.id,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 2,
            message_count: 1,
            unread_count: 0,
        };
        let msg = Message {
            id: MessageId::new(),
            account_id: acc.id,
            folder_id: fld.id,
            thread_id: None,
            uid: Uid(1),
            headers: MessageHeaders {
                rfc_message_id: Some("<a@b>".into()),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("a@b.com")],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "hi".into(),
                date: Utc::now(),
            },
            flags: vec![],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: "hi".into(),
            internal_date: Utc::now(),
        };
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        MessageRepo::new(db.pool())
            .upsert_envelope(&msg)
            .await
            .unwrap();

        let (engine, _ev) = SyncEngine::new(Arc::clone(&db));
        let engine = Arc::new(engine);
        let (jobs_tx, mut jobs_rx) = job_channel();
        engine.test_register_job_sender(acc.id, jobs_tx).await;

        // When: the user opens a message whose body is not cached
        let mid = msg.id;
        let fetch = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move { engine.fetch_body(mid).await }
        });
        let enqueued = jobs_rx.recv().await.expect("FetchBody job");

        // Then: body fetch goes to the account job queue (no second IMAP connect path)
        assert_eq!(enqueued.kind, JobKind::User);
        match enqueued.job {
            AccountJob::FetchBody { message_id, reply } => {
                assert_eq!(message_id, mid);
                let _ = reply.send(Ok(MessageBody::default()));
            }
            other => panic!("expected FetchBody, got {}", other.kind_label()),
        }
        assert!(fetch.await.unwrap().is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn idle_resumes_after_jobs() {
        // Given: IDLE would leave for a body-fetch job
        use crate::jobs::{drain_jobs, EnqueuedJob, JobKind, JobQueue};

        let (tx, mut rx) = job_channel();
        let mut pending = JobQueue::new();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(EnqueuedJob {
            kind: JobKind::User,
            job: AccountJob::EmptyTrash {
                folder_id: FolderId::new(),
                reply: reply_tx,
            },
        })
        .unwrap();

        // When: the worker drains jobs (same sequence as after IDLE DONE)
        let first = rx.recv().await.expect("job that woke idle");
        pending.push(first.kind, first.job);
        drain_jobs(&mut rx, &mut pending);
        while let Some((_kind, job)) = pending.pop_next() {
            crate::jobs::fail_job(job, SyncError::Cancelled);
            drain_jobs(&mut rx, &mut pending);
        }

        // Then: queue is empty so the account can re-enter IDLE
        assert!(pending.is_empty());
        assert!(matches!(reply_rx.await, Ok(Err(SyncError::Cancelled))));
    }

    #[tokio::test]
    async fn enqueue_sync_folder_returns_without_waiting() {
        // Given: engine with a fake worker that never replies
        use imt_core::{
            Address, AuthMethod, Folder, FolderRole, ImapConfig, SmtpConfig, Tls,
        };
        use imt_store::{AccountRepo, FolderRepo};

        let path = std::env::temp_dir().join(format!(
            "imt-engine-enqueue-sync-{}.sqlite3",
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
        let fld = Folder {
            id: FolderId::new(),
            account_id: acc.id,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 2,
            message_count: 0,
            unread_count: 0,
        };
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let (engine, _ev) = SyncEngine::new(Arc::clone(&db));
        let (jobs_tx, mut jobs_rx) = job_channel();
        engine.test_register_job_sender(acc.id, jobs_tx).await;

        // When: user folder sync is enqueued fire-and-forget
        let (outcome, reply) = engine
            .enqueue_sync_folder(acc.id, fld.id)
            .await
            .expect("enqueue");

        // Then: returns immediately with Synced; job sits on the account queue
        assert_eq!(outcome, SyncFolderOutcome::Synced);
        let reply = reply.expect("selectable folder has a reply channel");
        let enqueued = jobs_rx.try_recv().expect("job queued");
        assert_eq!(enqueued.kind, JobKind::User);
        match enqueued.job {
            AccountJob::SyncFolder { folder_id, reply: job_reply } => {
                assert_eq!(folder_id, fld.id);
                let _ = job_reply.send(Ok(()));
            }
            other => panic!("expected SyncFolder, got {}", other.kind_label()),
        }
        assert!(matches!(reply.await, Ok(Ok(()))));
        let _ = std::fs::remove_file(&path);
    }
}
