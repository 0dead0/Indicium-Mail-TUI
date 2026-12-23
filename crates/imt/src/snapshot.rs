//! In-memory snapshot of mail state, refreshed from `SyncEvent`s and
//! initial loads from the store. Provides O(1) sync reads for the TUI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use imt_core::{
    Account, AccountId, Draft, Flag, Folder, FolderId, Message, MessageBody, MessageId, SyncEvent,
};
use imt_store::{AccountRepo, Db, DraftRepo, FolderRepo, MessageRepo};
use lru::LruCache;

/// Number of messages loaded initially and per load-more page.
pub const MESSAGE_PAGE_SIZE: u32 = 500;

/// Read-only snapshot of mail state, shared with the TUI.
#[derive(Default)]
pub struct SnapshotInner {
    pub accounts: Vec<Account>,
    pub folders_by_account: HashMap<AccountId, Vec<Folder>>,
    pub messages_by_folder: HashMap<FolderId, Vec<Message>>,
    /// Per-folder loaded window size (starts at `MESSAGE_PAGE_SIZE`, grows on load-more).
    pub loaded_limits: HashMap<FolderId, u32>,
    /// Folders with an in-flight load-more query.
    pub loading_more: HashSet<FolderId>,
    /// Folders where all locally stored messages have already been loaded.
    pub exhausted_folders: HashSet<FolderId>,
    pub drafts: Vec<Draft>,
    pub status: String,
    /// Pending toast notifications for the TUI to drain (errors, new mail, etc).
    pub notifications: VecDeque<String>,
}

/// Insert a message into a folder vector while preserving the
/// "newest first" ordering by `(internal_date DESC, uid DESC)`.
pub(crate) fn insert_message_sorted(vec: &mut Vec<Message>, m: Message) {
    let pos = vec
        .binary_search_by(|x| (m.internal_date, m.uid.0).cmp(&(x.internal_date, x.uid.0)))
        .unwrap_or_else(|p| p);
    vec.insert(pos, m);
}

/// Cheap-clone handle to the snapshot.
#[derive(Clone)]
pub struct Snapshot {
    inner: Arc<RwLock<SnapshotInner>>,
    bodies: Arc<Mutex<LruCache<MessageId, MessageBody>>>,
    /// Per-folder async lock serializing SQLite refresh/load-more operations so
    /// a `MessageAdded`/`MessageRemoved` refresh cannot overwrite an expanded page.
    folder_locks: Arc<Mutex<HashMap<FolderId, Arc<tokio::sync::Mutex<()>>>>>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(SnapshotInner::default())),
            bodies: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(1000).unwrap()))),
            folder_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl Snapshot {
    /// Construct an empty snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a cached message body, if any.
    pub fn get_body(&self, id: MessageId) -> Option<MessageBody> {
        self.bodies.lock().unwrap().get(&id).cloned()
    }

    /// Insert a message body into the LRU cache.
    pub fn put_body(&self, id: MessageId, body: MessageBody) {
        self.bodies.lock().unwrap().put(id, body);
    }

    /// Read with a closure.
    pub fn read<R>(&self, f: impl FnOnce(&SnapshotInner) -> R) -> R {
        f(&*self.inner.read().unwrap())
    }

    /// Write with a closure.
    pub fn write<R>(&self, f: impl FnOnce(&mut SnapshotInner) -> R) -> R {
        f(&mut *self.inner.write().unwrap())
    }

    /// Set the status line text.
    pub fn set_status(&self, text: impl Into<String>) {
        self.write(|s| s.status = text.into());
    }

    /// Queue a toast notification (errors, new mail, etc).
    pub fn push_notification(&self, text: impl Into<String>) {
        self.write(|s| s.notifications.push_back(text.into()));
    }

    /// Drain the next pending notification, if any.
    pub fn pop_notification(&self) -> Option<String> {
        self.write(|s| s.notifications.pop_front())
    }

    /// Current loaded message window for `folder_id` (at least `MESSAGE_PAGE_SIZE`).
    pub fn folder_limit(&self, folder_id: FolderId) -> u32 {
        self.read(|s| {
            s.loaded_limits
                .get(&folder_id)
                .copied()
                .unwrap_or(MESSAGE_PAGE_SIZE)
        })
    }

    /// Mark `folder_id` as loading more messages if not already in flight or exhausted.
    /// Returns `true` when the caller should enqueue the load-more command.
    pub fn begin_load_more(&self, folder_id: FolderId) -> bool {
        self.write(|s| {
            if s.exhausted_folders.contains(&folder_id) {
                return false;
            }
            s.loading_more.insert(folder_id)
        })
    }

    /// Clear an in-flight load-more marker (e.g. if command enqueueing failed).
    #[cfg(test)]
    pub fn cancel_load_more(&self, folder_id: FolderId) {
        self.write(|s| {
            s.loading_more.remove(&folder_id);
        });
    }

    /// Whether a load-more query is currently in flight for `folder_id`.
    pub fn is_loading_more(&self, folder_id: FolderId) -> bool {
        self.read(|s| s.loading_more.contains(&folder_id))
    }

    /// Per-folder async lock to serialize DB refresh and load-more operations.
    fn folder_lock(&self, folder_id: FolderId) -> Arc<tokio::sync::Mutex<()>> {
        self.folder_locks
            .lock()
            .unwrap()
            .entry(folder_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Fetch the next page of older messages for `folder_id` from SQLite and
    /// append them to the snapshot, growing its `loaded_limits` window.
    pub async fn load_more_messages(&self, db: &Db, folder_id: FolderId) -> Result<usize> {
        self.load_more_messages_with_page_size(db, folder_id, MESSAGE_PAGE_SIZE)
            .await
    }

    /// Same as `load_more_messages`, with an explicit page size (useful in tests).
    pub async fn load_more_messages_with_page_size(
        &self,
        db: &Db,
        folder_id: FolderId,
        page_size: u32,
    ) -> Result<usize> {
        let started = std::time::Instant::now();
        let lock = self.folder_lock(folder_id);
        let _guard = lock.lock().await;

        let cursor = self.read(|s| {
            s.messages_by_folder.get(&folder_id).and_then(|v| {
                v.iter()
                    .min_by_key(|m| (m.internal_date, m.uid.0))
                    .map(|m| (m.internal_date, m.uid))
            })
        });
        let repo = MessageRepo::new(db.pool());
        let result = match cursor {
            Some((before_date, before_uid)) => {
                repo.list_by_folder_before(folder_id, before_date, before_uid, page_size)
                    .await
            }
            None => repo.list_by_folder(folder_id, page_size, 0).await,
        };
        match result {
            Ok(older) => {
                let fetched = older.len();
                let exhausted = (fetched as u32) < page_size;
                let total_loaded = self.write(|s| {
                    let entry = s.messages_by_folder.entry(folder_id).or_default();
                    let existing: HashSet<MessageId> = entry.iter().map(|m| m.id).collect();
                    for m in older {
                        if !existing.contains(&m.id) {
                            entry.push(m);
                        }
                    }
                    entry.sort_unstable_by(|a, b| {
                        (b.internal_date, b.uid.0).cmp(&(a.internal_date, a.uid.0))
                    });
                    let new_len = entry.len() as u32;
                    let prev_limit = s
                        .loaded_limits
                        .get(&folder_id)
                        .copied()
                        .unwrap_or(page_size);
                    let next_limit = if fetched > 0 {
                        new_len.max(prev_limit.saturating_add(page_size))
                    } else {
                        new_len.max(prev_limit)
                    };
                    s.loaded_limits.insert(folder_id, next_limit);
                    if exhausted {
                        s.exhausted_folders.insert(folder_id);
                    }
                    s.loading_more.remove(&folder_id);
                    new_len
                });
                tracing::info!(
                    target: "imt::snapshot",
                    folder = ?folder_id,
                    fetched,
                    total_loaded,
                    exhausted,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "loaded older messages"
                );
                Ok(fetched)
            }
            Err(e) => {
                self.write(|s| {
                    s.loading_more.remove(&folder_id);
                });
                Err(e.into())
            }
        }
    }

    /// Hydrate the snapshot from the database. Loads all accounts, folders,
    /// and recent messages per folder.
    pub async fn hydrate_from_db(&self, db: &Db) -> Result<()> {
        let pool = db.pool();
        let accounts = AccountRepo::new(pool).list().await?;
        let mut folders_by_account = HashMap::new();
        let mut messages_by_folder = HashMap::new();
        let mut loaded_limits = HashMap::new();
        let mut exhausted_folders = HashSet::new();
        for acc in &accounts {
            let folders = FolderRepo::new(pool).list_by_account(acc.id).await?;
            for f in &folders {
                let msgs = MessageRepo::new(pool)
                    .list_by_folder(f.id, MESSAGE_PAGE_SIZE, 0)
                    .await?;
                if (msgs.len() as u32) < MESSAGE_PAGE_SIZE {
                    exhausted_folders.insert(f.id);
                }
                loaded_limits.insert(f.id, MESSAGE_PAGE_SIZE);
                messages_by_folder.insert(f.id, msgs);
            }
            folders_by_account.insert(acc.id, folders);
        }
        let drafts = match accounts.first() {
            Some(a) => DraftRepo::new(pool).list_by_account(a.id).await?,
            None => Vec::new(),
        };
        self.write(|s| {
            s.accounts = accounts;
            s.folders_by_account = folders_by_account;
            s.messages_by_folder = messages_by_folder;
            s.loaded_limits = loaded_limits;
            s.exhausted_folders = exhausted_folders;
            s.loading_more.clear();
            s.drafts = drafts;
        });
        Ok(())
    }

    /// Apply a single sync event to the snapshot, refreshing affected rows
    /// from the database.
    pub async fn apply_event(&self, db: &Db, event: &SyncEvent) -> Result<()> {
        let pool = db.pool();
        match event {
            SyncEvent::AccountConnecting { .. } => self.set_status("connecting"),
            SyncEvent::AccountConnected { .. } => self.set_status("connected"),
            SyncEvent::AccountDisconnected { reason, .. } => {
                self.set_status(format!("disconnected: {}", reason))
            }
            SyncEvent::Error { message, .. } => {
                self.push_notification(format!("Error: {}", message));
                self.set_status(String::new());
            }
            SyncEvent::SyncStarted { .. } => self.set_status("syncing"),
            SyncEvent::SyncFinished { folder_id, .. } => {
                self.set_status("idle");
                if let Some(folder_id) = folder_id {
                    let updated = FolderRepo::new(pool).get(*folder_id).await?;
                    self.write(|s| {
                        for fs in s.folders_by_account.values_mut() {
                            if let Some(f) = fs.iter_mut().find(|f| f.id == *folder_id) {
                                *f = updated;
                                break;
                            }
                        }
                    });
                }
            }
            SyncEvent::FolderListUpdated { account_id } => {
                let folders = FolderRepo::new(pool).list_by_account(*account_id).await?;
                self.write(|s| {
                    s.folders_by_account.insert(*account_id, folders);
                });
            }
            SyncEvent::FolderCountsChanged { folder_id, total, unread } => {
                self.write(|s| {
                    for fs in s.folders_by_account.values_mut() {
                        if let Some(f) = fs.iter_mut().find(|f| f.id == *folder_id) {
                            f.message_count = *total;
                            f.unread_count = *unread;
                        }
                    }
                });
            }
            SyncEvent::MessageAdded {
                folder_id,
                message_id,
                notify,
            } => {
                let lock = self.folder_lock(*folder_id);
                let _guard = lock.lock().await;
                let limit = self.folder_limit(*folder_id);
                let msgs = MessageRepo::new(pool)
                    .list_by_folder(*folder_id, limit, 0)
                    .await?;
                // Toast only for live/incremental adds (notify=true), not backfill history.
                if *notify {
                    if let Some(msg) = msgs.iter().find(|m| m.id == *message_id) {
                        let is_inbox = self.read(|s| {
                            s.folders_by_account.values().any(|fs| {
                                fs.iter().any(|f| {
                                    f.id == *folder_id && f.role == imt_core::FolderRole::Inbox
                                })
                            })
                        });
                        if is_inbox && !msg.flags.contains(&imt_core::Flag::Seen) {
                            let from = msg
                                .headers
                                .from
                                .first()
                                .map(|a| a.format())
                                .unwrap_or_else(|| "Unknown".into());
                            self.push_notification(format!(
                                "New mail from {}:\n{}",
                                from, msg.headers.subject
                            ));
                        }
                    }
                }
                self.write(|s| {
                    if (msgs.len() as u32) < limit {
                        s.exhausted_folders.insert(*folder_id);
                    } else {
                        s.exhausted_folders.remove(folder_id);
                    }
                    s.messages_by_folder.insert(*folder_id, msgs);
                });
            }
            SyncEvent::MessageRemoved { folder_id, .. } => {
                let lock = self.folder_lock(*folder_id);
                let _guard = lock.lock().await;
                let limit = self.folder_limit(*folder_id);
                let msgs = MessageRepo::new(pool)
                    .list_by_folder(*folder_id, limit, 0)
                    .await?;
                self.write(|s| {
                    if (msgs.len() as u32) < limit {
                        s.exhausted_folders.insert(*folder_id);
                    }
                    s.messages_by_folder.insert(*folder_id, msgs);
                });
            }
            SyncEvent::MessageFlagsChanged { message_id, flags } => {
                let flags = flags.clone();
                self.write(|s| {
                    for msgs in s.messages_by_folder.values_mut() {
                        if let Some(m) = msgs.iter_mut().find(|m| m.id == *message_id) {
                            m.flags = flags.clone();
                        }
                    }
                });
            }
            SyncEvent::MessageBodyFetched { message_id } => {
                let msg = MessageRepo::new(pool).get(*message_id).await?;
                if let Some(body) = msg.body.clone() {
                    self.put_body(*message_id, body);
                }
            }
        }
        Ok(())
    }

    /// Mark a message read locally (idempotent).
    pub fn mark_local_read(&self, message_id: MessageId) {
        self.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message_id) {
                    if !m.flags.contains(&Flag::Seen) {
                        m.flags.push(Flag::Seen);
                    }
                }
            }
        });
    }

    /// Add an account to the snapshot immediately (engine will persist async).
    pub fn add_local_account(&self, account: Account) {
        self.write(|s| {
            s.accounts.push(account);
            s.accounts.sort_by_key(|a| a.order);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use imt_core::{Address, AuthMethod, FolderRole, ImapConfig, SmtpConfig, Tls};

    fn tmp_db_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "imt-snapshot-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn sample_account() -> Account {
        let auth = AuthMethod::Password {
            username: "me@example.com".into(),
        };
        Account {
            id: AccountId::new(),
            display_name: "Me".into(),
            address: Address {
                name: Some("Me".into()),
                email: "me@example.com".into(),
            },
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
        }
    }

    fn sample_folder(account_id: AccountId, uid_next: u32) -> Folder {
        Folder {
            id: FolderId::new(),
            account_id,
            path: "Sent".into(),
            name: "Sent".into(),
            role: FolderRole::Sent,
            uid_validity: 1,
            uid_next,
            message_count: 0,
            unread_count: 0,
        }
    }

    #[tokio::test]
    async fn sync_finished_reloads_folder_metadata_from_db() {
        // Given: snapshot holds a stale folder; DB already has post-sync uid_next
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let pool = db.pool();
        let account = sample_account();
        AccountRepo::new(pool).upsert(&account).await.unwrap();
        let folder = sample_folder(account.id, 0);
        FolderRepo::new(pool).upsert(&folder).await.unwrap();

        let snapshot = Snapshot::new();
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account
                .insert(account.id, vec![folder.clone()]);
        });

        let synced = Folder {
            uid_next: 42,
            message_count: 3,
            unread_count: 1,
            ..folder.clone()
        };
        FolderRepo::new(pool).upsert(&synced).await.unwrap();

        // When: folder sync completes
        snapshot
            .apply_event(
                &db,
                &SyncEvent::SyncFinished {
                    account_id: account.id,
                    folder_id: Some(folder.id),
                },
            )
            .await
            .unwrap();

        // Then: snapshot reflects DB metadata so the folder is no longer stale
        let in_snapshot = snapshot
            .read(|s| {
                s.folders_by_account
                    .get(&account.id)
                    .and_then(|fs| fs.iter().find(|f| f.id == folder.id).cloned())
            })
            .expect("folder in snapshot");
        assert_eq!(in_snapshot.uid_next, 42);
        assert_eq!(in_snapshot.message_count, 3);
        assert_eq!(in_snapshot.unread_count, 1);
        assert!(!in_snapshot.is_stale());

        let _ = std::fs::remove_file(&path);
    }

    fn sample_message(
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        secs_offset: i64,
    ) -> Message {
        let ts = chrono::DateTime::from_timestamp(1_700_000_000 + secs_offset, 0).unwrap();
        Message {
            id: MessageId::new(),
            account_id,
            folder_id,
            thread_id: None,
            uid: imt_core::Uid(uid),
            headers: imt_core::MessageHeaders {
                rfc_message_id: Some(format!("<msg-{uid}@example.com>")),
                in_reply_to: None,
                references: Vec::new(),
                from: vec![Address::named("Alice", "alice@example.com")],
                to: vec![Address::named("Me", "me@example.com")],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: format!("Subject {uid}"),
                date: ts,
            },
            flags: Vec::new(),
            size: 100,
            body: None,
            has_attachments: false,
            snippet: format!("Snippet {uid}"),
            internal_date: ts,
        }
    }

    async fn seed_folder_with_messages(
        count: u32,
    ) -> (std::path::PathBuf, Db, Account, Folder, Vec<Message>) {
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let pool = db.pool();
        let account = sample_account();
        AccountRepo::new(pool).upsert(&account).await.unwrap();
        let folder = sample_folder(account.id, count + 1);
        FolderRepo::new(pool).upsert(&folder).await.unwrap();
        let mut msgs = Vec::new();
        for i in 1..=count {
            let m = sample_message(account.id, folder.id, i, (i as i64) * 60);
            MessageRepo::new(pool).upsert_envelope(&m).await.unwrap();
            msgs.push(m);
        }
        (path, db, account, folder, msgs)
    }

    #[tokio::test]
    async fn load_more_appends_older_pages_and_stops_when_exhausted() {
        // Given: DB has 5 messages and snapshot initially holds the 2 newest (page size 2)
        let (path, db, account, folder, _msgs) = seed_folder_with_messages(5).await;
        let snapshot = Snapshot::new();
        let initial = MessageRepo::new(db.pool())
            .list_by_folder(folder.id, 2, 0)
            .await
            .unwrap();
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account.insert(account.id, vec![folder.clone()]);
            s.messages_by_folder.insert(folder.id, initial);
            s.loaded_limits.insert(folder.id, 2);
        });

        // When: loading the next page of 2 older messages
        assert!(snapshot.begin_load_more(folder.id));
        let fetched_first = snapshot
            .load_more_messages_with_page_size(&db, folder.id, 2)
            .await
            .unwrap();

        // Then: 4 newest messages are loaded in descending order and folder is not yet exhausted
        assert_eq!(fetched_first, 2);
        assert!(!snapshot.is_loading_more(folder.id));
        let uids: Vec<u32> = snapshot.read(|s| {
            s.messages_by_folder[&folder.id]
                .iter()
                .map(|m| m.uid.0)
                .collect()
        });
        assert_eq!(uids, vec![5, 4, 3, 2]);
        assert_eq!(snapshot.folder_limit(folder.id), 4);

        // When: loading the final partial page
        assert!(snapshot.begin_load_more(folder.id));
        let fetched_second = snapshot
            .load_more_messages_with_page_size(&db, folder.id, 2)
            .await
            .unwrap();

        // Then: all 5 messages are loaded and further begin_load_more calls are ignored
        assert_eq!(fetched_second, 1);
        let uids: Vec<u32> = snapshot.read(|s| {
            s.messages_by_folder[&folder.id]
                .iter()
                .map(|m| m.uid.0)
                .collect()
        });
        assert_eq!(uids, vec![5, 4, 3, 2, 1]);
        assert!(!snapshot.begin_load_more(folder.id));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn begin_load_more_deduplicates_in_flight_requests() {
        // Given: an unexhausted folder
        let snapshot = Snapshot::new();
        let folder_id = FolderId::new();

        // When: begin_load_more is called twice before completion
        let first = snapshot.begin_load_more(folder_id);
        let second = snapshot.begin_load_more(folder_id);

        // Then: only the first call proceeds while is_loading_more is true
        assert!(first);
        assert!(!second);
        assert!(snapshot.is_loading_more(folder_id));

        // When: cancelled
        snapshot.cancel_load_more(folder_id);

        // Then: loading flag clears and a new request can start
        assert!(!snapshot.is_loading_more(folder_id));
        assert!(snapshot.begin_load_more(folder_id));
    }

    #[tokio::test]
    async fn message_added_and_removed_preserve_expanded_folder_limit() {
        // Given: folder with 5 messages in DB, expanded in snapshot to limit 4
        let (path, db, account, folder, msgs) = seed_folder_with_messages(5).await;
        let snapshot = Snapshot::new();
        let initial = MessageRepo::new(db.pool())
            .list_by_folder(folder.id, 2, 0)
            .await
            .unwrap();
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account.insert(account.id, vec![folder.clone()]);
            s.messages_by_folder.insert(folder.id, initial);
            s.loaded_limits.insert(folder.id, 2);
        });
        snapshot
            .load_more_messages_with_page_size(&db, folder.id, 2)
            .await
            .unwrap();
        assert_eq!(snapshot.folder_limit(folder.id), 4);

        // When: a new message arrives and MessageAdded is applied
        let newest = sample_message(account.id, folder.id, 6, 6 * 60);
        MessageRepo::new(db.pool())
            .upsert_envelope(&newest)
            .await
            .unwrap();
        snapshot
            .apply_event(
                &db,
                &SyncEvent::MessageAdded {
                    folder_id: folder.id,
                    message_id: newest.id,
                    notify: false,
                },
            )
            .await
            .unwrap();

        // Then: snapshot keeps 4 messages (expanded limit), not truncated
        let len_after_add = snapshot.read(|s| s.messages_by_folder[&folder.id].len());
        assert_eq!(len_after_add, 4);

        // When: a message is removed and MessageRemoved is applied
        MessageRepo::new(db.pool())
            .delete_by_uid(folder.id, msgs[4].uid)
            .await
            .unwrap();
        snapshot
            .apply_event(
                &db,
                &SyncEvent::MessageRemoved {
                    folder_id: folder.id,
                    uid: msgs[4].uid,
                },
            )
            .await
            .unwrap();

        // Then: snapshot still keeps 4 messages using the expanded limit
        let len_after_remove = snapshot.read(|s| s.messages_by_folder[&folder.id].len());
        assert_eq!(len_after_remove, 4);

        let _ = std::fs::remove_file(&path);
    }

    async fn given_snapshot_with_initial_page(
        total_in_db: u32,
        page_size: u32,
    ) -> (std::path::PathBuf, Db, Account, Folder, Vec<Message>, Snapshot) {
        let (path, db, account, folder, msgs) = seed_folder_with_messages(total_in_db).await;
        let snapshot = Snapshot::new();
        let initial = MessageRepo::new(db.pool())
            .list_by_folder(folder.id, page_size, 0)
            .await
            .unwrap();
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account.insert(account.id, vec![folder.clone()]);
            s.messages_by_folder.insert(folder.id, initial);
            s.loaded_limits.insert(folder.id, page_size);
        });
        (path, db, account, folder, msgs, snapshot)
    }

    fn snapshot_uids(snapshot: &Snapshot, folder_id: FolderId) -> Vec<u32> {
        snapshot.read(|s| {
            s.messages_by_folder[&folder_id]
                .iter()
                .map(|m| m.uid.0)
                .collect()
        })
    }

    #[tokio::test]
    async fn concurrent_sync_refresh_and_load_more_preserve_expanded_window() {
        // Tests that overlapping MessageAdded/MessageRemoved events and load_more_messages
        // never overwrite an expanded folder window back to the initial page size.
        for _ in 0..10 {
            // Given: folder with 6 messages in DB and initial window of 2 in snapshot
            let (path, db, account, folder, msgs, snapshot) =
                given_snapshot_with_initial_page(6, 2).await;
            let newest = sample_message(account.id, folder.id, 7, 7 * 60);
            MessageRepo::new(db.pool())
                .upsert_envelope(&newest)
                .await
                .unwrap();

            // When: MessageAdded refresh and load_more run concurrently on the same folder
            let add_event = SyncEvent::MessageAdded {
                folder_id: folder.id,
                message_id: newest.id,
                notify: false,
            };
            let (load_res, add_res) = tokio::join!(
                snapshot.load_more_messages_with_page_size(&db, folder.id, 2),
                snapshot.apply_event(&db, &add_event),
            );
            load_res.unwrap();
            add_res.unwrap();

            // Then: expanded limit of 4 is preserved and not truncated back to 2
            assert_eq!(snapshot.folder_limit(folder.id), 4);
            assert!(snapshot_uids(&snapshot, folder.id).len() >= 4);

            // When: MessageRemoved refresh and another load_more run concurrently
            MessageRepo::new(db.pool())
                .delete_by_uid(folder.id, msgs[5].uid)
                .await
                .unwrap();
            let remove_event = SyncEvent::MessageRemoved {
                folder_id: folder.id,
                uid: msgs[5].uid,
            };
            let (load2_res, rem_res) = tokio::join!(
                snapshot.load_more_messages_with_page_size(&db, folder.id, 2),
                snapshot.apply_event(&db, &remove_event),
            );
            load2_res.unwrap();
            rem_res.unwrap();

            // Then: expanded limit of 6 is preserved and not truncated back to 4
            assert_eq!(snapshot.folder_limit(folder.id), 6);
            assert_eq!(snapshot_uids(&snapshot, folder.id).len(), 6);

            let _ = std::fs::remove_file(&path);
        }
    }

    #[tokio::test]
    async fn load_more_after_top_insertion_and_removal_never_skips_or_stalls() {
        // Tests that keyset pagination neither stalls on duplicates when a newer message is
        // inserted at the top nor skips an older message when a newer message is removed.
        // Given: DB has 6 messages [6..1] and snapshot holds the 2 newest [6, 5]
        let (path, db, account, folder, msgs, snapshot) =
            given_snapshot_with_initial_page(6, 2).await;

        // When: a newer message (uid 7) is inserted at the top of DB before load_more runs
        let newest = sample_message(account.id, folder.id, 7, 7 * 60);
        MessageRepo::new(db.pool())
            .upsert_envelope(&newest)
            .await
            .unwrap();
        let fetched_after_insert = snapshot
            .load_more_messages_with_page_size(&db, folder.id, 2)
            .await
            .unwrap();

        // Then: load_more fetches [4, 3] without duplicate-only stall
        assert_eq!(fetched_after_insert, 2);
        assert_eq!(snapshot_uids(&snapshot, folder.id), vec![6, 5, 4, 3]);

        // When: a newer message (uid 6) is deleted from DB before the next load_more runs
        MessageRepo::new(db.pool())
            .delete_by_uid(folder.id, msgs[5].uid)
            .await
            .unwrap();
        let fetched_after_remove = snapshot
            .load_more_messages_with_page_size(&db, folder.id, 2)
            .await
            .unwrap();

        // Then: load_more fetches [2, 1] without skipping uid 2
        assert_eq!(fetched_after_remove, 2);
        assert_eq!(snapshot_uids(&snapshot, folder.id), vec![6, 5, 4, 3, 2, 1]);

        let _ = std::fs::remove_file(&path);
    }
}
