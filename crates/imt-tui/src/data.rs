//! Data source abstraction and an in-memory mock implementation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use imt_core::{
    Account, AccountId, Address, AuthMethod, Draft, DraftId, Flag, Folder, FolderId, FolderRole,
    ImapConfig, Message, MessageBody, MessageHeaders, MessageId, NewAccountForm, SmtpConfig, Tls,
    Uid,
};

/// Abstract source of mail data the TUI talks to.
pub trait DataSource: Send + Sync {
    /// All configured accounts.
    fn accounts(&self) -> Vec<Account>;
    /// Folders for an account.
    fn folders(&self, account: AccountId) -> Vec<Folder>;
    /// Messages in a folder (envelopes).
    fn messages(&self, folder: FolderId) -> Vec<Message>;
    /// Number of unread messages currently loaded for `folder`, or `None` when
    /// no messages are loaded in memory for that folder.
    fn folder_unread_count(&self, folder: FolderId) -> Option<u32> {
        let msgs = self.messages(folder);
        if msgs.is_empty() {
            None
        } else {
            Some(msgs.iter().filter(|m| m.is_unread()).count() as u32)
        }
    }
    /// Cached full body for a message, if already loaded. Does not trigger a network fetch.
    fn message_body(&self, message: MessageId) -> Option<MessageBody>;
    /// Changes to hits that may be outside the visible folder window.
    fn search_revision(&self) -> u64 {
        0
    }
    /// Monotonic revision of in-memory snapshot state (accounts, folders, messages, flags).
    /// Returns 0 when the data source does not track revisions (always poll on tick).
    fn snapshot_revision(&self) -> u64 {
        0
    }
    /// Read a selected search hit from local storage on a cache miss.
    fn stored_search_body(&self, _message: MessageId) -> Option<MessageBody> {
        None
    }
    /// Request an asynchronous fetch of the full body for `message` if not cached. Default: no-op.
    fn request_body(&self, _message: MessageId) {}
    /// True while a body fetch for `message` is already in flight (skip redundant retries).
    fn is_body_fetch_in_flight(&self, _message: MessageId) -> bool {
        false
    }
    /// All messages in the same conversation as `message`, oldest-first.
    /// Default returns just the message itself (no threading).
    fn thread(&self, message: MessageId) -> Vec<Message> {
        let _ = message;
        Vec::new()
    }
    /// Number of messages in the same conversation as `message`.
    /// Defaults to `self.thread(message).len()`.
    fn thread_count(&self, message: MessageId) -> usize {
        self.thread(message).len()
    }
    /// Persist a draft.
    fn save_draft(&self, draft: &Draft) -> anyhow::Result<()>;
    /// Send a draft via the corresponding account.
    fn send(&self, draft: &Draft) -> anyhow::Result<()>;
    /// Mark a message read.
    fn mark_read(&self, message: MessageId);
    /// Set the flagged state of a message.
    fn set_flagged(&self, message: MessageId, flagged: bool);
    /// Search for messages matching `query`. Returns matching message ids.
    fn search(&self, query: &str) -> Vec<MessageId>;
    /// Search for a page of envelopes matching `query`, optionally scoped to an account
    /// and/or folder, ordered newest-first.
    ///
    /// Default implementation filters the in-memory folder envelopes.
    fn search_messages(
        &self,
        account: Option<AccountId>,
        folder: Option<FolderId>,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Vec<Message> {
        let parsed = imt_core::parse_search_query(query);
        if query.is_empty() || imt_core::is_empty_search(&parsed) {
            return Vec::new();
        }
        let folders: Vec<FolderId> = match (account, folder) {
            (_, Some(fid)) => vec![fid],
            (Some(aid), None) => self.folders(aid).into_iter().map(|f| f.id).collect(),
            (None, None) => self
                .accounts()
                .into_iter()
                .flat_map(|a| self.folders(a.id))
                .map(|f| f.id)
                .collect(),
        };
        let mut out = Vec::new();
        for fid in folders {
            for m in self.messages(fid) {
                if imt_core::matches_message(&m, &parsed) {
                    out.push(m);
                }
            }
        }
        out.sort_by(|a, b| {
            b.internal_date
                .cmp(&a.internal_date)
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        out.into_iter().skip(offset as usize).take(limit as usize).collect()
    }
    /// Add a new account from an onboarding form. Default: not supported.
    fn add_account(&self, _form: NewAccountForm) -> anyhow::Result<AccountId> {
        anyhow::bail!("add_account not supported by this data source")
    }
    /// Update an existing account from a form. `password` is optional - if
    /// `None`, the existing stored password is kept. Default: not supported.
    fn update_account(&self, _id: AccountId, _form: NewAccountForm, _password_changed: bool) -> anyhow::Result<()> {
        anyhow::bail!("update_account not supported by this data source")
    }
    /// Delete an account and all its data. Default: not supported.
    fn delete_account(&self, _id: AccountId) -> anyhow::Result<()> {
        anyhow::bail!("delete_account not supported by this data source")
    }
    /// Set or unset the `\Seen` flag on a message.
    fn set_seen(&self, _message: MessageId, _seen: bool) {}
    /// Move a message to another folder. Default: no-op.
    fn move_message(&self, _message: MessageId, _dest_folder: FolderId) -> anyhow::Result<()> {
        Ok(())
    }
    /// Delete a message (typically by moving to Trash). Default: no-op.
    fn delete_message(&self, _message: MessageId) -> anyhow::Result<()> {
        Ok(())
    }
    /// Mark a message as spam: set the spam flag and move to Junk.
    fn mark_as_spam(&self, _message: MessageId) -> anyhow::Result<()> {
        anyhow::bail!("mark_as_spam not supported by this data source")
    }
    /// Mark a message as not spam: clear the spam flag and move to Inbox.
    fn mark_as_not_spam(&self, _message: MessageId) -> anyhow::Result<()> {
        anyhow::bail!("mark_as_not_spam not supported by this data source")
    }
    /// Permanently delete every message in `folder` (intended for Trash).
    /// Default: no-op.
    fn empty_trash(&self, _folder: FolderId) -> anyhow::Result<()> {
        Ok(())
    }
    /// Trigger a sync. `None` arguments mean "all". Default: no-op.
    fn refresh(&self, _account: Option<AccountId>, _folder: Option<FolderId>) {}
    /// Trigger a background sync (e.g. periodic auto-refresh) that yields to user work.
    /// Defaults to `refresh` for simple/mock implementations.
    fn refresh_background(&self, account: Option<AccountId>, folder: Option<FolderId>) {
        self.refresh(account, folder);
    }
    /// Current backend status string (e.g. "syncing", "idle", "connecting").
    /// Default: empty.
    fn status(&self) -> String { String::new() }
    /// Pop the next pending toast notification, if any. Default: None.
    fn pop_notification(&self) -> Option<String> { None }
    /// Request loading the next page of older messages for `folder`. Default: no-op.
    fn load_more_messages(&self, _folder: FolderId) {}
    /// Whether a load-more request is currently in flight for `folder`. Default: false.
    fn is_loading_more(&self, _folder: FolderId) -> bool { false }
}

#[derive(Default)]
struct InnerStore {
    accounts: Vec<Account>,
    folders: HashMap<AccountId, Vec<Folder>>,
    messages: HashMap<FolderId, Vec<Message>>,
    bodies: HashMap<MessageId, MessageBody>,
    drafts: Vec<Draft>,
}

/// In-memory `DataSource` with seeded sample data, useful for development.
#[derive(Clone)]
pub struct InMemoryDataSource {
    inner: Arc<Mutex<InnerStore>>,
    /// Recorded `refresh` calls (newest last). For tests.
    refreshes: Arc<Mutex<Vec<(Option<AccountId>, Option<FolderId>)>>>,
    /// Recorded `refresh_background` calls (newest last). For tests.
    background_refreshes: Arc<Mutex<Vec<(Option<AccountId>, Option<FolderId>)>>>,
    /// Recorded `load_more_messages` calls (newest last). For tests.
    load_more_calls: Arc<Mutex<Vec<FolderId>>>,
    /// Folders currently marked as loading more messages. For tests.
    loading_more: Arc<Mutex<HashSet<FolderId>>>,
    /// Recorded body-fetch requests (newest last). For tests.
    body_requests: Arc<Mutex<Vec<MessageId>>>,
}

impl InMemoryDataSource {
    /// Build an empty data source.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(InnerStore::default())),
            refreshes: Arc::new(Mutex::new(Vec::new())),
            background_refreshes: Arc::new(Mutex::new(Vec::new())),
            load_more_calls: Arc::new(Mutex::new(Vec::new())),
            loading_more: Arc::new(Mutex::new(HashSet::new())),
            body_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Build a data source pre-populated with sample accounts and messages.
    pub fn sample() -> Self {
        let me = Self::new();
        me.seed();
        me
    }

    /// Drain recorded `refresh` invocations (test helper).
    pub fn take_refreshes(&self) -> Vec<(Option<AccountId>, Option<FolderId>)> {
        std::mem::take(&mut *self.refreshes.lock().unwrap())
    }

    /// Drain recorded `refresh_background` invocations (test helper).
    pub fn take_background_refreshes(&self) -> Vec<(Option<AccountId>, Option<FolderId>)> {
        std::mem::take(&mut *self.background_refreshes.lock().unwrap())
    }

    /// Drain recorded body-fetch requests (test helper).
    pub fn take_body_requests(&self) -> Vec<MessageId> {
        std::mem::take(&mut *self.body_requests.lock().unwrap())
    }

    /// Remove all cached bodies (both from the body cache and message envelopes)
    /// to simulate uncached messages in tests.
    pub fn clear_bodies(&self) {
        let mut store = self.inner.lock().unwrap();
        store.bodies.clear();
        for msgs in store.messages.values_mut() {
            for m in msgs.iter_mut() {
                m.body = None;
            }
        }
    }

    /// Resolve a special-role folder for the account that owns `message`.
    fn folder_role_for(&self, message: MessageId, role: FolderRole) -> anyhow::Result<FolderId> {
        let label = match role {
            FolderRole::Trash => "Trash",
            FolderRole::Junk => "Junk",
            FolderRole::Inbox => "Inbox",
            _ => "folder",
        };
        let store = self.inner.lock().unwrap();
        let acc = store
            .messages
            .values()
            .flatten()
            .find(|m| m.id == message)
            .map(|m| m.account_id)
            .or_else(|| store.accounts.first().map(|a| a.id));
        acc.and_then(|aid| {
            store
                .folders
                .get(&aid)
                .and_then(|fs| fs.iter().find(|f| f.role == role).map(|f| f.id))
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No {label} folder configured - cannot complete action. Move to a folder instead."
            )
        })
    }

    /// Drain recorded `load_more_messages` invocations (test helper).
    pub fn take_load_more_calls(&self) -> Vec<FolderId> {
        std::mem::take(&mut *self.load_more_calls.lock().unwrap())
    }

    /// Mark a folder as loading more messages (test helper).
    pub fn set_loading_more(&self, folder: FolderId, loading: bool) {
        let mut set = self.loading_more.lock().unwrap();
        if loading {
            set.insert(folder);
        } else {
            set.remove(&folder);
        }
    }

    /// Set `message_count` on a folder (test helper).
    pub fn set_folder_message_count(&self, folder: FolderId, count: u32) {
        let mut store = self.inner.lock().unwrap();
        for folders in store.folders.values_mut() {
            if let Some(f) = folders.iter_mut().find(|f| f.id == folder) {
                f.message_count = count;
                return;
            }
        }
    }

    /// Resolve Trash for the account that owns `message`.
    fn trash_for(&self, message: MessageId) -> anyhow::Result<FolderId> {
        self.folder_role_for(message, FolderRole::Trash)
    }

    /// Set `uid_next` on a folder (test helper for stale / fresh scenarios).
    pub fn set_folder_uid_next(&self, folder: FolderId, uid_next: u32) {
        let mut store = self.inner.lock().unwrap();
        for folders in store.folders.values_mut() {
            if let Some(f) = folders.iter_mut().find(|f| f.id == folder) {
                f.uid_next = uid_next;
                return;
            }
        }
    }

    /// Test helper: set IMAP INTERNALDATE for a message (any folder).
    pub fn set_test_internal_date(&self, id: MessageId, date: chrono::DateTime<chrono::Utc>) {
        let mut store = self.inner.lock().unwrap();
        for msgs in store.messages.values_mut() {
            if let Some(m) = msgs.iter_mut().find(|m| m.id == id) {
                m.internal_date = date;
                return;
            }
        }
    }

    /// Insert a simple envelope into a folder (test helper).
    pub fn insert_test_message(&self, folder_id: FolderId, subject: &str) -> MessageId {
        use chrono::Utc;
        use imt_core::{Flag, Message, MessageHeaders, Uid};
        let mut store = self.inner.lock().unwrap();
        let account_id = store
            .folders
            .iter()
            .find_map(|(aid, fs)| fs.iter().any(|f| f.id == folder_id).then_some(*aid))
            .expect("folder belongs to an account");
        let uid = store
            .messages
            .get(&folder_id)
            .map(|ms| ms.iter().map(|m| m.uid.0).max().unwrap_or(0) + 1)
            .unwrap_or(1);
        let id = MessageId::new();
        let now = Utc::now();
        let msg = Message {
            id,
            account_id,
            folder_id,
            thread_id: None,
            uid: Uid(uid),
            headers: MessageHeaders {
                rfc_message_id: Some(format!("<test-{uid}@example.com>")),
                in_reply_to: None,
                references: Vec::new(),
                from: vec![Address::new("test@example.com")],
                to: Vec::new(),
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: subject.to_string(),
                date: now,
            },
            flags: vec![Flag::Seen],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: subject.to_string(),
            internal_date: now,
        };
        store.messages.entry(folder_id).or_default().push(msg);
        id
    }

    fn seed(&self) {
        let now = Utc::now();
        let mut store = self.inner.lock().unwrap();

        let acc1 = make_account("Personal", "alice@example.com", 0);
        let acc2 = make_account("Work", "alice.j@corp.io", 1);
        let acc1_id = acc1.id;
        let acc2_id = acc2.id;

        let folders1 = make_folders(acc1_id);
        let folders2 = make_folders(acc2_id);

        let inbox1 = folders1[0].id;
        let inbox2 = folders2[0].id;

        let me1 = acc1.address.clone();
        let me2 = acc2.address.clone();

        let msgs1 = sample_messages(acc1_id, inbox1, &me1, now, 0);
        let msgs2 = sample_messages(acc2_id, inbox2, &me2, now, 100);

        for m in msgs1.iter().chain(msgs2.iter()) {
            if let Some(b) = m.body.clone() {
                store.bodies.insert(m.id, b);
            }
        }

        store.accounts.push(acc1);
        store.accounts.push(acc2);
        store.folders.insert(acc1_id, folders1);
        store.folders.insert(acc2_id, folders2);
        store.messages.insert(inbox1, msgs1);
        store.messages.insert(inbox2, msgs2);
    }
}

impl Default for InMemoryDataSource {
    fn default() -> Self {
        Self::new()
    }
}

impl DataSource for InMemoryDataSource {
    fn accounts(&self) -> Vec<Account> {
        let store = self.inner.lock().unwrap();
        let mut accs = store.accounts.clone();
        accs.sort_by_key(|a| a.order);
        accs
    }

    fn folders(&self, account: AccountId) -> Vec<Folder> {
        let store = self.inner.lock().unwrap();
        let mut folders = store.folders.get(&account).cloned().unwrap_or_default();
        folders.sort_by_key(|f| (f.role.sort_key(), f.name.to_lowercase()));
        folders
    }

    fn messages(&self, folder: FolderId) -> Vec<Message> {
        let store = self.inner.lock().unwrap();
        let mut msgs = store.messages.get(&folder).cloned().unwrap_or_default();
        msgs.sort_by(|a, b| b.internal_date.cmp(&a.internal_date));
        msgs
    }

    fn message_body(&self, message: MessageId) -> Option<MessageBody> {
        let store = self.inner.lock().unwrap();
        store.bodies.get(&message).cloned()
    }

    fn request_body(&self, message: MessageId) {
        self.body_requests.lock().unwrap().push(message);
    }

    fn thread(&self, message: MessageId) -> Vec<Message> {
        let store = self.inner.lock().unwrap();
        crate::thread::collect_thread_refs(store.messages.values().flatten(), message)
            .into_iter()
            .cloned()
            .collect()
    }

    fn thread_count(&self, message: MessageId) -> usize {
        let store = self.inner.lock().unwrap();
        crate::thread::count_thread(store.messages.values().flatten(), message)
    }

    fn save_draft(&self, draft: &Draft) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        if let Some(existing) = store.drafts.iter_mut().find(|d| d.id == draft.id) {
            *existing = draft.clone();
        } else {
            store.drafts.push(draft.clone());
        }
        Ok(())
    }

    fn send(&self, draft: &Draft) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        store.drafts.retain(|d| d.id != draft.id);
        Ok(())
    }

    fn mark_read(&self, message: MessageId) {
        self.set_seen(message, true);
    }

    fn set_seen(&self, message: MessageId, seen: bool) {
        let mut store = self.inner.lock().unwrap();
        for msgs in store.messages.values_mut() {
            for m in msgs.iter_mut() {
                if m.id == message {
                    let has = m.flags.contains(&Flag::Seen);
                    if seen && !has {
                        m.flags.push(Flag::Seen);
                    } else if !seen && has {
                        m.flags.retain(|f| f != &Flag::Seen);
                    }
                }
            }
        }
    }

    fn move_message(&self, message: MessageId, dest_folder: FolderId) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        let mut moving: Option<imt_core::Message> = None;
        for msgs in store.messages.values_mut() {
            if let Some(pos) = msgs.iter().position(|m| m.id == message) {
                let mut m = msgs.remove(pos);
                m.folder_id = dest_folder;
                moving = Some(m);
                break;
            }
        }
        if let Some(m) = moving {
            store.messages.entry(dest_folder).or_default().push(m);
        }
        Ok(())
    }

    fn delete_message(&self, message: MessageId) -> anyhow::Result<()> {
        let trash_id = self.trash_for(message)?;
        self.move_message(message, trash_id)
    }

    fn mark_as_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let junk_id = self.folder_role_for(message, FolderRole::Junk)?;
        {
            let mut store = self.inner.lock().unwrap();
            for msgs in store.messages.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    if !m.is_spam() {
                        m.flags.push(Flag::spam());
                    }
                    break;
                }
            }
        }
        self.move_message(message, junk_id)
    }

    fn mark_as_not_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let inbox_id = self.folder_role_for(message, FolderRole::Inbox)?;
        {
            let mut store = self.inner.lock().unwrap();
            for msgs in store.messages.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    m.flags.retain(|f| f != &Flag::spam());
                    break;
                }
            }
        }
        self.move_message(message, inbox_id)
    }

    fn empty_trash(&self, folder: FolderId) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        store.messages.insert(folder, Vec::new());
        if let Some(fs) = store.folders.values_mut().find(|fs| fs.iter().any(|f| f.id == folder)) {
            if let Some(f) = fs.iter_mut().find(|f| f.id == folder) {
                f.message_count = 0;
                f.unread_count = 0;
            }
        }
        Ok(())
    }

    fn set_flagged(&self, message: MessageId, flagged: bool) {
        let mut store = self.inner.lock().unwrap();
        for msgs in store.messages.values_mut() {
            for m in msgs.iter_mut() {
                if m.id == message {
                    m.flags.retain(|f| *f != Flag::Flagged);
                    if flagged {
                        m.flags.push(Flag::Flagged);
                    }
                }
            }
        }
    }

    fn add_account(&self, form: NewAccountForm) -> anyhow::Result<AccountId> {
        let mut store = self.inner.lock().unwrap();
        let order = store.accounts.len() as i32;
        let account = form.into_account(order);
        let id = account.id;
        let folders = make_folders(id);
        store.folders.insert(id, folders);
        store.accounts.push(account);
        Ok(id)
    }

    fn update_account(&self, id: AccountId, form: NewAccountForm, _pw_changed: bool) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        let pos = store.accounts.iter().position(|a| a.id == id)
            .ok_or_else(|| anyhow::anyhow!("account not found"))?;
        let order = store.accounts[pos].order;
        let mut updated = form.into_account(order);
        updated.id = id;
        store.accounts[pos] = updated;
        Ok(())
    }

    fn delete_account(&self, id: AccountId) -> anyhow::Result<()> {
        let mut store = self.inner.lock().unwrap();
        store.accounts.retain(|a| a.id != id);
        store.folders.remove(&id);
        Ok(())
    }

    fn search(&self, query: &str) -> Vec<MessageId> {
        let parsed = imt_core::parse_search_query(query);
        let store = self.inner.lock().unwrap();
        let mut out = Vec::new();
        for msgs in store.messages.values() {
            for m in msgs {
                if imt_core::matches_message(m, &parsed) {
                    out.push(m.id);
                }
            }
        }
        out
    }

    fn refresh(&self, account: Option<AccountId>, folder: Option<FolderId>) {
        self.refreshes.lock().unwrap().push((account, folder));
    }

    fn refresh_background(&self, account: Option<AccountId>, folder: Option<FolderId>) {
        self.background_refreshes
            .lock()
            .unwrap()
            .push((account, folder));
        self.refreshes.lock().unwrap().push((account, folder));
    }

    fn load_more_messages(&self, folder: FolderId) {
        self.load_more_calls.lock().unwrap().push(folder);
    }

    fn is_loading_more(&self, folder: FolderId) -> bool {
        self.loading_more.lock().unwrap().contains(&folder)
    }
}

fn make_account(name: &str, email: &str, order: i32) -> Account {
    let id = AccountId::new();
    let auth = AuthMethod::Password { username: email.to_string() };
    Account {
        id,
        display_name: name.to_string(),
        address: Address::named(name, email),
        imap: ImapConfig {
            host: "imap.example.com".to_string(),
            port: 993,
            tls: Tls::Implicit,
            auth: auth.clone(),
        },
        smtp: SmtpConfig {
            host: "smtp.example.com".to_string(),
            port: 465,
            tls: Tls::Implicit,
            auth,
        },
        order,
        keep_on_server: true,
    }
}

fn make_folders(account_id: AccountId) -> Vec<Folder> {
    let mk = |path: &str, name: &str, role: FolderRole, total: u32, unread: u32| Folder {
        id: FolderId::new(),
        account_id,
        path: path.to_string(),
        name: name.to_string(),
        role,
        uid_validity: 1,
        uid_next: total + 1,
        message_count: total,
        unread_count: unread,
    };
    vec![
        mk("INBOX", "Inbox", FolderRole::Inbox, 12, 4),
        mk("Sent", "Sent", FolderRole::Sent, 7, 0),
        mk("Drafts", "Drafts", FolderRole::Drafts, 2, 0),
        mk("Spam", "Spam", FolderRole::Junk, 0, 0),
        mk("Trash", "Trash", FolderRole::Trash, 0, 0),
        mk("Archive", "Archive", FolderRole::Archive, 34, 0),
    ]
}

fn sample_messages(
    account_id: AccountId,
    folder_id: FolderId,
    me: &Address,
    now: chrono::DateTime<Utc>,
    seed: u32,
) -> Vec<Message> {
    let entries: Vec<(&str, &str, &str, &str, bool, bool)> = vec![
        (
            "Bob Builder",
            "bob@build.io",
            "Re: project kickoff",
            "Sounds good. Let's meet Tuesday at 10. I'll bring the timeline draft so we can iterate together.",
            false,
            false,
        ),
        (
            "GitHub",
            "noreply@github.com",
            "[indicium/mail] PR #42 ready for review",
            "Carol has requested your review on PR #42 - 'Add IMAP idle support'.",
            true,
            false,
        ),
        (
            "Newsletter",
            "weekly@rust-lang.org",
            "This Week in Rust 528",
            "Hello and welcome to another issue of This Week in Rust!",
            false,
            false,
        ),
        (
            "Carol Chen",
            "carol@corp.io",
            "Lunch on Friday?",
            "Hey! Wanted to catch up. Are you free for lunch Friday around 12:30 at the usual place?",
            true,
            true,
        ),
        (
            "Dropbox",
            "no-reply@dropbox.com",
            "Your shared folder was updated",
            "Files were added to 'Designs/2026-Q2' by Eli.",
            false,
            false,
        ),
        (
            "Eli Park",
            "eli@studio.dev",
            "HTML mockup attached",
            "<html><body><h1>New brand</h1><p>Hi <b>there</b>,</p><p>Take a look at the attached mockups and let me know what you think.</p><ul><li>Color tokens</li><li>Type scale</li></ul></body></html>",
            true,
            false,
        ),
        (
            "Frank Ortiz",
            "frank@hosting.net",
            "Server maintenance window",
            "We'll be performing scheduled maintenance on Sunday between 02:00 and 04:00 UTC.",
            false,
            false,
        ),
        (
            "Gina Lee",
            "gina@finance.io",
            "Q1 expense report",
            "Attached is the Q1 expense report for your records. Let me know if anything looks off.",
            false,
            false,
        ),
        (
            "Heinrich M.",
            "heinrich@verein.de",
            "Vereinstreffen am Donnerstag",
            "Hallo zusammen, wir treffen uns am Donnerstag um 19 Uhr im Vereinsheim.",
            true,
            false,
        ),
        (
            "Ivy Stack",
            "ivy@notify.app",
            "You have 3 new mentions",
            "Three new mentions in #engineering. Tap to review them now.",
            false,
            false,
        ),
        (
            "Jules Romero",
            "jules@design.studio",
            "Contract for review",
            "Please find attached the latest version of the contract. Comments welcome.",
            false,
            true,
        ),
        (
            "Karen Cho",
            "karen@team.work",
            "Welcome to the team!",
            "We're excited to have you on board. Here are a few resources to get you started.",
            false,
            false,
        ),
    ];

    entries
        .into_iter()
        .enumerate()
        .map(|(i, (name, email, subject, body, unread, flagged))| {
            let hours_ago = (i as i64 + 1) * 7 + seed as i64;
            let date = now - Duration::hours(hours_ago);
            let from = Address::named(name, email);
            let is_html = body.starts_with("<html");
            let body_obj = if is_html {
                MessageBody {
                    text_plain: None,
                    text_html: Some(body.to_string()),
                    attachments: Vec::new(),
                }
            } else {
                MessageBody {
                    text_plain: Some(body.to_string()),
                    text_html: None,
                    attachments: Vec::new(),
                }
            };
            let snippet: String = body
                .chars()
                .filter(|c| !matches!(c, '<' | '>'))
                .take(120)
                .collect();
            let mut flags = Vec::new();
            if !unread {
                flags.push(Flag::Seen);
            }
            if flagged {
                flags.push(Flag::Flagged);
            }
            Message {
                id: MessageId::new(),
                account_id,
                folder_id,
                thread_id: None,
                uid: Uid((seed + i as u32 + 1) as u32),
                headers: MessageHeaders {
                    rfc_message_id: Some(format!("<sample-{}-{}@example.com>", seed, i)),
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![from],
                    to: vec![me.clone()],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: subject.to_string(),
                    date,
                },
                flags,
                size: body.len() as u64,
                body: Some(body_obj),
                has_attachments: false,
                snippet,
                internal_date: date,
            }
        })
        .collect()
}

/// Helper: make a fresh empty `Draft` for a given account.
pub fn empty_draft(account_id: AccountId, from: Address) -> Draft {
    let now = Utc::now();
    Draft {
        id: DraftId::new(),
        account_id,
        kind: imt_core::draft::DraftKind::New,
        in_reply_to: None,
        from,
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: String::new(),
        body_text: String::new(),
        attachments: Vec::new(),
        created_at: now,
        updated_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given_sample_inbox_message() -> (InMemoryDataSource, MessageId, FolderId, FolderId) {
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let inbox = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .expect("inbox")
            .id;
        let junk = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Junk)
            .expect("junk")
            .id;
        let msg_id = ds.messages(inbox)[0].id;
        (ds, msg_id, inbox, junk)
    }

    #[test]
    fn mark_as_spam_sets_spam_flag_and_moves_to_junk() {
        // Given: a selected inbox message and a Junk folder
        let (ds, msg_id, _inbox, junk) = given_sample_inbox_message();

        // When: mark as spam runs
        ds.mark_as_spam(msg_id).expect("mark as spam");

        // Then: the message has the spam flag and lives in Junk
        let in_junk = ds
            .messages(junk)
            .into_iter()
            .find(|m| m.id == msg_id)
            .expect("message in junk");
        assert!(in_junk.is_spam());
    }

    #[test]
    fn mark_as_spam_spam_flag_is_not_star() {
        // Given: a message marked as spam
        let (ds, msg_id, inbox, junk) = given_sample_inbox_message();
        let was_flagged = ds
            .messages(inbox)
            .into_iter()
            .find(|m| m.id == msg_id)
            .unwrap()
            .is_flagged();
        ds.mark_as_spam(msg_id).unwrap();

        // When: its flags are read
        let m = ds.messages(junk).into_iter().find(|m| m.id == msg_id).unwrap();

        // Then: spam is set and `\Flagged` is unchanged (not implied)
        assert!(m.is_spam());
        assert_eq!(m.is_flagged(), was_flagged);
    }

    #[test]
    fn mark_as_spam_without_junk_errors() {
        // Given: an account with no Junk folder
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let inbox = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let msg_id = ds.messages(inbox)[0].id;
        {
            let mut store = ds.inner.lock().unwrap();
            if let Some(fs) = store.folders.get_mut(&acc) {
                fs.retain(|f| f.role != FolderRole::Junk);
            }
        }

        // When: mark as spam runs
        let err = ds.mark_as_spam(msg_id).expect_err("should fail without junk");

        // Then: an explicit error is returned and the message is not dropped silently
        assert!(err.to_string().contains("No Junk"));
        let still = ds.messages(inbox).into_iter().find(|m| m.id == msg_id);
        assert!(still.is_some());
        assert!(!still.unwrap().is_spam());
    }

    #[test]
    fn mark_as_not_spam_clears_flag_and_moves_to_inbox() {
        // Given: a spam message in Junk and an Inbox folder
        let (ds, msg_id, inbox, junk) = given_sample_inbox_message();
        ds.mark_as_spam(msg_id).unwrap();
        assert!(ds.messages(junk).iter().any(|m| m.id == msg_id));

        // When: mark as not spam runs
        ds.mark_as_not_spam(msg_id).expect("not spam");

        // Then: `$Junk` is cleared and the message lives in Inbox
        let m = ds
            .messages(inbox)
            .into_iter()
            .find(|m| m.id == msg_id)
            .expect("message in inbox");
        assert!(!m.is_spam());
        assert!(ds.messages(junk).iter().all(|m| m.id != msg_id));
    }

    #[test]
    fn mark_as_not_spam_without_inbox_errors() {
        // Given: an account with no Inbox folder
        let (ds, msg_id, _inbox, junk) = given_sample_inbox_message();
        ds.mark_as_spam(msg_id).unwrap();
        let acc = ds.accounts()[0].id;
        {
            let mut store = ds.inner.lock().unwrap();
            if let Some(fs) = store.folders.get_mut(&acc) {
                fs.retain(|f| f.role != FolderRole::Inbox);
            }
        }

        // When: mark as not spam runs
        let err = ds.mark_as_not_spam(msg_id).expect_err("should fail without inbox");

        // Then: an explicit error is returned and the message is not dropped silently
        assert!(err.to_string().contains("No Inbox"));
        assert!(ds.messages(junk).iter().any(|m| m.id == msg_id && m.is_spam()));
    }

    #[test]
    fn search_after_filters_by_local_internal_date() {
        // Given: two inbox messages straddling a local calendar day
        use chrono::{Local, NaiveDate, TimeZone};
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let inbox = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let day = NaiveDate::from_ymd_opt(2024, 6, 15).unwrap();
        let day_start = Local
            .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
            .single()
            .unwrap()
            .with_timezone(&Utc);
        let kept_id;
        {
            let mut store = ds.inner.lock().unwrap();
            for msgs in store.messages.values_mut() {
                for m in msgs.iter_mut() {
                    m.internal_date = day_start - chrono::Duration::days(30);
                }
            }
            let msgs = store.messages.get_mut(&inbox).unwrap();
            assert!(msgs.len() >= 2);
            msgs[0].internal_date = day_start - chrono::Duration::seconds(1);
            msgs[1].internal_date = day_start;
            kept_id = msgs[1].id;
        }

        // When: search is after:2024-06-15
        let ids = ds.search("after:2024-06-15");

        // Then: only the on-or-after message is returned
        assert_eq!(ids, vec![kept_id]);
    }

    #[test]
    fn search_multi_token_requires_all_tokens() {
        // Given: an inbox message whose subject contains "Invoice" but not "december"
        let ds = InMemoryDataSource::sample();
        let acc = ds.accounts()[0].id;
        let inbox = ds
            .folders(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let hit_id;
        {
            let mut store = ds.inner.lock().unwrap();
            let msgs = store.messages.get_mut(&inbox).unwrap();
            msgs[0].headers.subject = "Invoice from Alice".into();
            msgs[0].snippet = "please review".into();
            hit_id = msgs[0].id;
            for m in msgs.iter_mut().skip(1) {
                m.headers.subject = "unrelated".into();
                m.snippet = "unrelated".into();
            }
        }

        // When: search is invoice december
        let both = ds.search("invoice december");
        // Then: AND fails
        assert!(both.is_empty());

        // When: search is invoice alice
        let either = ds.search("invoice alice");
        // Then: both tokens match the same message
        assert_eq!(either, vec![hit_id]);
    }

    #[test]
    fn search_after_nope_alone_returns_all() {
        // Given: sample messages
        let ds = InMemoryDataSource::sample();
        let all: usize = ds
            .accounts()
            .iter()
            .map(|a| {
                ds.folders(a.id)
                    .into_iter()
                    .map(|f| ds.messages(f.id).len())
                    .sum::<usize>()
            })
            .sum();

        // When: search is after:nope
        let ids = ds.search("after:nope");

        // Then: ignored token leaves an unfiltered match set
        assert_eq!(ids.len(), all);
    }
}
