//! Adapter that exposes the live `SyncEngine` + `Snapshot` as the TUI's `DataSource`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use imt_core::{
    Account, AccountId, Draft, Flag, Folder, FolderId, FolderRole, Message, MessageBody, MessageId,
    NewAccountForm,
};

fn folder_sort_key(role: FolderRole) -> u8 {
    match role {
        FolderRole::Inbox => 0,
        FolderRole::Other => 1,
        FolderRole::Archive => 2,
        FolderRole::Sent => 3,
        FolderRole::Junk => 4,
        FolderRole::Trash => 5,
        FolderRole::Drafts => 6,
    }
}
use imt_store::{Db, DraftRepo};
use imt_sync::SyncEngine;
use imt_tui::DataSource;
use tokio::sync::{mpsc, Notify};

use crate::snapshot::Snapshot;

/// Asynchronous commands posted from the sync `DataSource` to a worker that
/// owns the `SyncEngine`. Fire-and-forget; results land via `SyncEvent`s.
pub enum Command {
    AddAccount { account: Account, password: String, oauth_exchange: Option<imt_sync::engine::OAuthExchange> },
    UpdateAccount { account: Account, password: Option<String> },
    DeleteAccount { id: AccountId },
    SaveDraft(Draft),
    Send(Draft),
    SetFlag { message_id: MessageId, flag: Flag, add: bool },
    SyncFolder { account: AccountId, folder: FolderId },
    SyncAccount { account: AccountId },
    SyncAll,
    Move { message_id: MessageId, dest_folder: FolderId },
    EmptyTrash { folder: FolderId },
}

impl Command {
    fn status_label(&self) -> &'static str {
        match self {
            Command::AddAccount { .. } => "adding account",
            Command::UpdateAccount { .. } => "updating account",
            Command::DeleteAccount { .. } => "deleting account",
            Command::SaveDraft(_) => "saving draft",
            Command::Send(_) => "sending",
            Command::SetFlag { .. } => "updating",
            Command::SyncFolder { .. } | Command::SyncAccount { .. } | Command::SyncAll => "syncing",
            Command::Move { .. } => "moving",
            Command::EmptyTrash { .. } => "emptying trash",
        }
    }
}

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

/// Sync-trait adapter the TUI talks to. Network writes enqueue a `Command`;
/// body fetches go through a latest-wins `BodyFetchQueue`; local SQLite
/// pagination runs immediately on a spawned task so it never stalls behind
/// queued IMAP jobs.
#[derive(Clone)]
pub struct SyncDataSource {
    pub snapshot: Snapshot,
    pub db: Arc<Db>,
    pub rt: tokio::runtime::Handle,
    pub commands: mpsc::UnboundedSender<Command>,
    pub command_queue: Arc<Mutex<VecDeque<&'static str>>>,
    pub body_fetch_queue: BodyFetchQueue,
}

impl SyncDataSource {
    pub fn new(
        snapshot: Snapshot,
        db: Arc<Db>,
        commands: mpsc::UnboundedSender<Command>,
    ) -> Self {
        Self {
            snapshot,
            db,
            rt: tokio::runtime::Handle::current(),
            commands,
            command_queue: Arc::new(Mutex::new(VecDeque::new())),
            body_fetch_queue: BodyFetchQueue::new(),
        }
    }

    fn enqueue_command(&self, cmd: Command) -> Result<()> {
        let mut q = self.command_queue.lock().unwrap();
        q.push_back(cmd.status_label());
        if self.commands.send(cmd).is_err() {
            q.pop_back();
            anyhow::bail!("engine channel closed");
        }
        Ok(())
    }

    fn folder_role_for(&self, message: MessageId, role: FolderRole) -> anyhow::Result<FolderId> {
        let label = match role {
            FolderRole::Trash => "Trash",
            FolderRole::Junk => "Junk",
            FolderRole::Inbox => "Inbox",
            _ => "folder",
        };
        self.snapshot
            .read(|s| {
                s.messages_by_folder
                    .iter()
                    .find(|(_, msgs)| msgs.iter().any(|m| m.id == message))
                    .and_then(|(_fid, msgs)| msgs.iter().find(|m| m.id == message).map(|m| m.account_id))
                    .and_then(|aid| s.folders_by_account.get(&aid))
                    .and_then(|fs| fs.iter().find(|f| f.role == role).map(|f| f.id))
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No {label} folder configured - cannot complete action. Move to a folder instead."
                )
            })
    }

    fn trash_for(&self, message: MessageId) -> anyhow::Result<FolderId> {
        self.folder_role_for(message, FolderRole::Trash)
    }
}

impl DataSource for SyncDataSource {
    fn accounts(&self) -> Vec<Account> {
        self.snapshot.read(|s| s.accounts.clone())
    }

    fn folders(&self, account: AccountId) -> Vec<Folder> {
        let mut folders = self
            .snapshot
            .read(|s| s.folders_by_account.get(&account).cloned().unwrap_or_default());
        folders.sort_by_key(|f| (folder_sort_key(f.role), f.name.to_lowercase()));
        folders
    }

    fn messages(&self, folder: FolderId) -> Vec<Message> {
        self.snapshot.read(|s| {
            let mut msgs = s.messages_by_folder.get(&folder).cloned().unwrap_or_default();
            // Defensive: should be a no-op given the pre-sorted invariant maintained
            // by snapshot inserts. Kept as a fallback against any path that pushes
            // unsorted (e.g. bulk reloads from the DB whose ordering is trusted).
            msgs.sort_unstable_by(|a, b| {
                (b.internal_date, b.uid.0).cmp(&(a.internal_date, a.uid.0))
            });
            msgs
        })
    }

    fn message_body(&self, message: MessageId) -> Option<MessageBody> {
        self.snapshot.get_body(message)
    }

    fn cached_message_body(&self, message: MessageId) -> Option<MessageBody> {
        self.snapshot.get_body(message)
    }

    fn request_body(&self, message: MessageId) {
        if self.snapshot.get_body(message).is_some() {
            return;
        }
        self.body_fetch_queue.enqueue(message);
    }

    fn request_message_body(&self, message: MessageId) {
        self.request_body(message);
    }

    fn is_body_fetch_in_flight(&self, message: MessageId) -> bool {
        self.body_fetch_queue.is_in_flight(message)
    }

    fn thread(&self, message: MessageId) -> Vec<Message> {
        // Gather messages across all loaded folders so replies in Sent (etc.)
        // group with the original.
        let all: Vec<Message> = self
            .snapshot
            .read(|s| s.messages_by_folder.values().flatten().cloned().collect());
        imt_tui::thread::collect_thread(&all, message)
    }

    fn save_draft(&self, draft: &Draft) -> Result<()> {
        self.enqueue_command(Command::SaveDraft(draft.clone()))
    }

    fn send(&self, draft: &Draft) -> Result<()> {
        self.enqueue_command(Command::Send(draft.clone()))
    }

    fn mark_read(&self, message: MessageId) {
        self.snapshot.mark_local_read(message);
        let _ = self.enqueue_command(Command::SetFlag { message_id: message, flag: Flag::Seen, add: true });
    }

    fn set_seen(&self, message: MessageId, seen: bool) {
        self.snapshot.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    let has = m.flags.contains(&Flag::Seen);
                    if seen && !has {
                        m.flags.push(Flag::Seen);
                    } else if !seen && has {
                        m.flags.retain(|f| f != &Flag::Seen);
                    }
                }
            }
        });
        let _ = self.enqueue_command(Command::SetFlag { message_id: message, flag: Flag::Seen, add: seen });
    }

    fn toggle_flag(&self, message: MessageId) {
        let was_flagged = self.snapshot.read(|s| {
            s.messages_by_folder.values().flatten().find(|m| m.id == message)
                .map(|m| m.flags.contains(&Flag::Flagged)).unwrap_or(false)
        });
        let desired = !was_flagged;
        self.snapshot.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    let has = m.flags.contains(&Flag::Flagged);
                    if desired && !has {
                        m.flags.push(Flag::Flagged);
                    } else if !desired && has {
                        m.flags.retain(|f| f != &Flag::Flagged);
                    }
                }
            }
        });
        let _ = self.enqueue_command(Command::SetFlag { message_id: message, flag: Flag::Flagged, add: desired });
    }

    fn move_message(&self, message: MessageId, dest_folder: FolderId) -> anyhow::Result<()> {
        // Send the engine command first; if the channel is closed we abort
        // without mutating the snapshot, so the UI stays consistent.
        self.enqueue_command(Command::Move { message_id: message, dest_folder })?;
        let src_folder = self.snapshot.read(|s| {
            s.messages_by_folder.iter()
                .find(|(_, msgs)| msgs.iter().any(|m| m.id == message))
                .map(|(fid, _)| *fid)
        });
        if let Some(src) = src_folder {
            self.snapshot.write(|s| {
                if let Some(msgs) = s.messages_by_folder.get_mut(&src) {
                    if let Some(pos) = msgs.iter().position(|m| m.id == message) {
                        let mut m = msgs.remove(pos);
                        m.folder_id = dest_folder;
                        let dest = s.messages_by_folder.entry(dest_folder).or_default();
                        crate::snapshot::insert_message_sorted(dest, m);
                    }
                }
            });
        }
        Ok(())
    }

    fn empty_trash(&self, folder: FolderId) -> anyhow::Result<()> {
        // Optimistic: clear local snapshot immediately so the UI reflects the
        // empty trash without waiting for the IMAP round-trip.
        self.snapshot.write(|s| {
            s.messages_by_folder.insert(folder, Vec::new());
            for fs in s.folders_by_account.values_mut() {
                if let Some(f) = fs.iter_mut().find(|f| f.id == folder) {
                    f.message_count = 0;
                    f.unread_count = 0;
                }
            }
        });
        self.enqueue_command(Command::EmptyTrash { folder })?;
        Ok(())
    }

    fn delete_message(&self, message: MessageId) -> anyhow::Result<()> {
        let dest = self.trash_for(message)?;
        self.move_message(message, dest)
    }

    fn mark_as_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let junk_id = self.folder_role_for(message, FolderRole::Junk)?;
        // Enqueue before mutating the snapshot so a closed channel cannot leave
        // a local $Junk flag with no engine command.
        self.enqueue_command(Command::SetFlag {
            message_id: message,
            flag: Flag::spam(),
            add: true,
        })?;
        self.snapshot.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    if !m.is_spam() {
                        m.flags.push(Flag::spam());
                    }
                    break;
                }
            }
        });
        self.move_message(message, junk_id)
    }

    fn mark_as_not_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let inbox_id = self.folder_role_for(message, FolderRole::Inbox)?;
        self.snapshot.write(|s| {
            for msgs in s.messages_by_folder.values_mut() {
                if let Some(m) = msgs.iter_mut().find(|m| m.id == message) {
                    m.flags.retain(|f| f != &Flag::spam());
                    break;
                }
            }
        });
        let _ = self.enqueue_command(Command::SetFlag {
            message_id: message,
            flag: Flag::spam(),
            add: false,
        });
        self.move_message(message, inbox_id)
    }

    fn search(&self, query: &str) -> Vec<MessageId> {
        let parsed = imt_core::parse_search_query(query);
        self.snapshot.read(|s| {
            let mut out = Vec::new();
            for msgs in s.messages_by_folder.values() {
                for m in msgs {
                    if !imt_core::matches_date_bounds(m.internal_date, parsed.after, parsed.before) {
                        continue;
                    }
                    let hay = format!(
                        "{} {} {}",
                        m.headers.subject,
                        m.headers.from.iter().map(|a| a.format()).collect::<Vec<_>>().join(" "),
                        m.snippet
                    );
                    if imt_core::matches_search_text(&hay, &parsed.text) {
                        out.push(m.id);
                    }
                }
            }
            out
        })
    }

    fn add_account(&self, form: NewAccountForm) -> Result<AccountId> {
        let order = self.snapshot.read(|s| s.accounts.len() as i32);
        let password = form.password.clone();
        let oauth_exchange = if form.is_oauth2() && !form.oauth_code.is_empty() {
            Some(imt_sync::engine::OAuthExchange {
                client_id: form.oauth_client_id.clone(),
                client_secret: form.oauth_client_secret.clone(),
                code: form.oauth_code.clone(),
                verifier: form.oauth_verifier.clone(),
                redirect_uri: form.oauth_redirect_uri.clone(),
            })
        } else {
            None
        };
        let account = form.into_account(order);
        let id = account.id;
        self.snapshot.add_local_account(account.clone());
        self.enqueue_command(Command::AddAccount { account, password, oauth_exchange })?;
        Ok(id)
    }

    fn update_account(&self, id: AccountId, form: NewAccountForm, pw_changed: bool) -> Result<()> {
        let existing_order = self.snapshot.read(|s| {
            s.accounts.iter().find(|a| a.id == id).map(|a| a.order).unwrap_or(0)
        });
        let password = if pw_changed { Some(form.password.clone()) } else { None };
        let mut account = form.into_account(existing_order);
        account.id = id;
        self.snapshot.write(|s| {
            if let Some(pos) = s.accounts.iter().position(|a| a.id == id) {
                s.accounts[pos] = account.clone();
            }
        });
        self.enqueue_command(Command::UpdateAccount { account, password })?;
        Ok(())
    }

    fn delete_account(&self, id: AccountId) -> Result<()> {
        self.snapshot.write(|s| {
            s.accounts.retain(|a| a.id != id);
            s.folders_by_account.remove(&id);
        });
        self.enqueue_command(Command::DeleteAccount { id })?;
        Ok(())
    }

    fn status(&self) -> String {
        let base = self.snapshot.read(|s| s.status.clone());
        let pending_fetches = self.body_fetch_queue.pending_count();
        let pending_commands = self.command_queue.lock().unwrap();
        format_status(&base, &pending_commands, pending_fetches)
    }

    fn pop_notification(&self) -> Option<String> {
        self.snapshot.pop_notification()
    }

    fn refresh(&self, account: Option<AccountId>, folder: Option<FolderId>) {
        let cmd = match (account, folder) {
            (Some(a), Some(f)) => Command::SyncFolder { account: a, folder: f },
            (Some(a), None) => Command::SyncAccount { account: a },
            _ => Command::SyncAll,
        };
        let _ = self.enqueue_command(cmd);
    }

    fn load_more_messages(&self, folder: FolderId) {
        if self.snapshot.begin_load_more(folder) {
            let snapshot = self.snapshot.clone();
            let db = self.db.clone();
            self.rt.spawn(async move {
                if let Err(e) = snapshot.load_more_messages(&db, folder).await {
                    snapshot.push_notification(format!("Load older messages failed: {}", e));
                }
            });
        }
    }

    fn is_loading_more(&self, folder: FolderId) -> bool {
        self.snapshot.is_loading_more(folder)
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

/// Enqueue every bulk-sync folder without holding the command worker, then
/// surface per-folder failures as notifications.
async fn enqueue_bulk_sync(
    engine: &SyncEngine,
    snapshot: &Snapshot,
    folders: impl Iterator<Item = (AccountId, Folder)>,
) {
    let mut replies = Vec::new();
    for (aid, f) in folders.filter(|(_, f)| imt_net::is_bulk_sync_folder(&f.path)) {
        match engine.enqueue_sync_folder_background(aid, f.id).await {
            Ok(rx) => replies.push((f.path, rx)),
            Err(e) => snapshot.push_notification(format!("Sync failed: {}", e)),
        }
    }
    for (path, rx) in replies {
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => snapshot.push_notification(format!("Sync failed ({path}): {e}")),
            Err(_) => {} // worker cancelled / dropped
        }
    }
}

struct CommandGuard<'a> {
    queue: &'a Mutex<VecDeque<&'static str>>,
}

impl Drop for CommandGuard<'_> {
    fn drop(&mut self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.pop_front();
    }
}

fn is_quiet_base_status(base_status: &str) -> bool {
    base_status.is_empty()
        || base_status.eq_ignore_ascii_case("idle")
        || base_status.eq_ignore_ascii_case("connected")
}

fn format_command_queue(base_status: &str, pending_commands: &VecDeque<&'static str>) -> Option<String> {
    let base_is_syncing = base_status.eq_ignore_ascii_case("syncing");
    let cmds: Vec<&'static str> = pending_commands
        .iter()
        .copied()
        .filter(|&label| !(base_is_syncing && label == "syncing"))
        .collect();
    let first = *cmds.first()?;
    if cmds.len() == 1 {
        return Some(first.to_string());
    }
    if cmds.iter().all(|&c| c == first) {
        if first == "syncing" {
            Some("syncing".to_string())
        } else {
            Some(format!("{first} ({})", cmds.len()))
        }
    } else {
        Some(format!("{first} (+{})", cmds.len() - 1))
    }
}

fn format_status(
    base_status: &str,
    pending_commands: &VecDeque<&'static str>,
    pending_fetches: usize,
) -> String {
    if pending_commands.is_empty() && pending_fetches == 0 {
        return base_status.to_string();
    }
    let mut parts = Vec::with_capacity(3);
    if !is_quiet_base_status(base_status) {
        parts.push(base_status.to_string());
    }
    if let Some(cmd_label) = format_command_queue(base_status, pending_commands) {
        parts.push(cmd_label);
    }
    if pending_fetches > 0 {
        let fetch_label = if pending_fetches == 1 {
            "fetching body".to_string()
        } else {
            format!("fetching ({pending_fetches})")
        };
        parts.push(fetch_label);
    }
    parts.join(" · ")
}

/// Handle commands by dispatching to the `SyncEngine`. Runs until the
/// command channel is closed.
pub async fn command_worker(
    engine: Arc<SyncEngine>,
    db: Arc<Db>,
    snapshot: Snapshot,
    command_queue: Arc<Mutex<VecDeque<&'static str>>>,
    mut rx: mpsc::UnboundedReceiver<Command>,
) {
    while let Some(cmd) = rx.recv().await {
        let _guard = CommandGuard { queue: &command_queue };
        match cmd {
            Command::AddAccount { account, password, oauth_exchange } => {
                let id = account.id;
                if let Err(e) = engine.add_account(account, password, oauth_exchange).await {
                    snapshot.push_notification(format!("Add account failed: {}", e));
                    snapshot.write(|s| s.accounts.retain(|a| a.id != id));
                }
            }
            Command::UpdateAccount { account, password } => {
                let id = account.id;
                if let Err(e) = engine.update_account(account, password).await {
                    snapshot.push_notification(format!("Update account failed: {}", e));
                } else {
                    snapshot.push_notification("Account updated".to_string());
                    let _ = id;
                }
            }
            Command::DeleteAccount { id } => {
                if let Err(e) = engine.remove_account(id).await {
                    snapshot.push_notification(format!("Delete account failed: {}", e));
                } else {
                    snapshot.push_notification("Account deleted".to_string());
                }
            }
            Command::SaveDraft(draft) => {
                if let Err(e) = DraftRepo::new(db.pool()).upsert(&draft).await {
                    snapshot.push_notification(format!("Save draft failed: {}", e));
                } else {
                    // Best-effort: also append to IMAP Drafts folder so it appears when navigating there.
                    if let Err(e) = engine.save_draft_to_imap(&draft).await {
                        tracing::warn!("save_draft_to_imap: {}", e);
                    } else {
                        // Re-sync the Drafts folder so the new draft appears immediately.
                        let drafts_folder = snapshot.read(|s| {
                            s.folders_by_account.values()
                                .flat_map(|fs| fs.iter())
                                .find(|f| f.role == imt_core::FolderRole::Drafts)
                                .map(|f| (f.account_id, f.id))
                        });
                        if let Some((aid, fid)) = drafts_folder {
                            if let Err(e) = engine.sync_folder(aid, fid).await {
                                tracing::warn!("sync drafts folder: {}", e);
                            }
                        }
                    }
                    snapshot.push_notification("Draft saved".to_string());
                }
            }
            Command::Send(draft) => {
                if let Err(e) = engine.send(&draft).await {
                    snapshot.push_notification(format!("Send failed: {}", e));
                } else {
                    snapshot.push_notification("Sent".to_string());
                }
            }
            Command::SyncFolder { account, folder } => {
                // Enqueue and detach so FetchBody is not blocked behind folder sync.
                match engine.enqueue_sync_folder(account, folder).await {
                    Ok((_outcome, Some(reply_rx))) => {
                        let snapshot = snapshot.clone();
                        tokio::spawn(async move {
                            match reply_rx.await {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    snapshot.push_notification(format!("Sync failed: {e}"))
                                }
                                Err(_) => {}
                            }
                        });
                    }
                    Ok((_, None)) => {} // non-selectable skip
                    Err(e) => snapshot.push_notification(format!("Sync failed: {e}")),
                }
            }
            Command::SyncAccount { account } => {
                let folders = snapshot.read(|s| {
                    s.folders_by_account
                        .get(&account)
                        .cloned()
                        .unwrap_or_default()
                });
                // Detach so FetchBody / flags are not blocked behind bulk sync.
                let engine = Arc::clone(&engine);
                let snapshot = snapshot.clone();
                tokio::spawn(async move {
                    enqueue_bulk_sync(&engine, &snapshot, folders.into_iter().map(|f| (account, f)))
                        .await;
                });
            }
            Command::Move { message_id, dest_folder } => {
                if let Err(e) = engine.move_message(message_id, dest_folder).await {
                    snapshot.push_notification(format!("Move failed: {}", e));
                }
            }
            Command::EmptyTrash { folder } => {
                if let Err(e) = engine.empty_trash(folder).await {
                    snapshot.push_notification(format!("Empty Trash failed: {}", e));
                } else {
                    snapshot.push_notification("Trash emptied".to_string());
                }
            }
            Command::SyncAll => {
                let folders = snapshot.read(|s| {
                    s.folders_by_account
                        .iter()
                        .flat_map(|(aid, fs)| fs.iter().map(move |f| (*aid, f.clone())))
                        .collect::<Vec<_>>()
                });
                let engine = Arc::clone(&engine);
                let snapshot = snapshot.clone();
                tokio::spawn(async move {
                    enqueue_bulk_sync(&engine, &snapshot, folders.into_iter()).await;
                });
            }
            Command::SetFlag { message_id, flag, add } => {
                if let Err(e) = engine.set_flag(message_id, flag, add).await {
                    snapshot.push_notification(format!("Set flag failed: {}", e));
                }
            }
        }
    }
}

#[cfg(test)]
mod e2e_pagination_tests {
    use super::*;
    use imt_core::{
        Address, AuthMethod, ImapConfig, Message, MessageHeaders, SmtpConfig, Tls, Uid,
    };
    use imt_store::{AccountRepo, FolderRepo, MessageRepo};
    use imt_tui::keymap::{Focus, KeyAction};
    use imt_tui::{ui, App};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Duration;

    fn render_screen_text(app: &mut App) -> String {
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::draw(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    async fn seed_inbox_with_messages(
        count: u32,
    ) -> (std::path::PathBuf, Arc<Db>, Snapshot, SyncDataSource, mpsc::UnboundedReceiver<Command>) {
        let path = std::env::temp_dir().join(format!(
            "imt-e2e-pagination-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Db::open(&path).await.unwrap());
        let pool = db.pool();

        let auth = AuthMethod::Password {
            username: "me@example.com".into(),
        };
        let account = Account {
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
        AccountRepo::new(pool).upsert(&account).await.unwrap();

        let folder = Folder {
            id: FolderId::new(),
            account_id: account.id,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: count + 1,
            message_count: count,
            unread_count: count,
        };
        FolderRepo::new(pool).upsert(&folder).await.unwrap();

        let repo = MessageRepo::new(pool);
        for i in 1..=count {
            let ts = chrono::DateTime::from_timestamp(1_700_000_000 + (i as i64) * 60, 0).unwrap();
            let msg = Message {
                id: MessageId::new(),
                account_id: account.id,
                folder_id: folder.id,
                thread_id: None,
                uid: Uid(i),
                headers: MessageHeaders {
                    rfc_message_id: Some(format!("<e2e-{i}@example.com>")),
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![Address::named("Sender", "sender@example.com")],
                    to: vec![Address::named("Me", "me@example.com")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: format!("Mail #{i}"),
                    date: ts,
                },
                flags: Vec::new(),
                size: 100,
                body: None,
                has_attachments: false,
                snippet: format!("Snippet #{i}"),
                internal_date: ts,
            };
            repo.upsert_envelope(&msg).await.unwrap();
        }

        let snapshot = Snapshot::new();
        snapshot.hydrate_from_db(&db).await.unwrap();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let data = SyncDataSource::new(snapshot.clone(), db.clone(), cmd_tx);
        (path, db, snapshot, data, cmd_rx)
    }

    async fn wait_for_loaded_count(app: &mut App, expected: usize) {
        for _ in 0..100 {
            app.tick();
            if app.messages.len() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for app.messages.len() == {} (got {})",
            expected,
            app.messages.len()
        );
    }

    #[tokio::test]
    async fn scroll_to_bottom_loads_next_pages_immediately_even_when_imap_queue_is_blocked() {
        // Given: real SQLite DB with 1050 messages in INBOX, hydrated snapshot (500 loaded),
        //        and an intentionally unconsumed IMAP command queue (simulating slow FetchBody/SyncFolder)
        let (path, _db, _snapshot, data, _blocked_cmd_rx) = seed_inbox_with_messages(1050).await;
        let mut app = App::new(Arc::new(data));
        app.focus = Focus::MessageList;

        // Then: initial rendered TUI shows 500/1050 in the list pane title
        assert_eq!(app.messages.len(), 500);
        let initial_frame = render_screen_text(&mut app);
        assert!(
            initial_frame.contains("500/1050"),
            "expected 500/1050 in initial frame:\n{initial_frame}"
        );

        // When: user jumps to the last loaded message (G) while IMAP queue is blocked
        app.dispatch(KeyAction::Bottom);
        wait_for_loaded_count(&mut app, 1000).await;

        // Then: next 500 older messages load immediately and rendered UI updates to 1000/1050
        let second_frame = render_screen_text(&mut app);
        assert!(
            second_frame.contains("1000/1050"),
            "expected 1000/1050 in frame after first load-more:\n{second_frame}"
        );

        // When: user jumps to the bottom again
        app.dispatch(KeyAction::Bottom);
        wait_for_loaded_count(&mut app, 1050).await;

        // Then: final 50 messages load and truncated ratio disappears from the title
        let final_frame = render_screen_text(&mut app);
        assert!(
            !final_frame.contains("/1050"),
            "expected complete title without /1050 ratio:\n{final_frame}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn scroll_to_bottom_stops_cleanly_when_local_db_exhausted_below_server_count() {
        // Tests that when local SQLite has fewer messages than IMAP folder.message_count
        // (e.g. during backfill of an 88k inbox), load-more stops cleanly once local rows run out.
        // Given: SQLite has 550 local messages while folder.message_count reports 88094
        let (path, _db, snapshot, data, _cmd_rx) = seed_inbox_with_messages(550).await;
        let folder_id = snapshot.read(|s| {
            s.folders_by_account
                .values()
                .flatten()
                .next()
                .expect("inbox")
                .id
        });
        snapshot.write(|s| {
            for fs in s.folders_by_account.values_mut() {
                if let Some(f) = fs.iter_mut().find(|f| f.id == folder_id) {
                    f.message_count = 88_094;
                }
            }
        });
        let mut app = App::new(Arc::new(data));
        app.focus = Focus::MessageList;

        // When: user jumps to the bottom to load the remaining 50 local messages
        app.dispatch(KeyAction::Bottom);
        wait_for_loaded_count(&mut app, 550).await;

        // When: user scrolls down / jumps to bottom again after local rows are exhausted
        app.dispatch(KeyAction::Bottom);
        app.dispatch(KeyAction::Down);
        tokio::time::sleep(Duration::from_millis(50)).await;
        app.tick();

        // Then: list stays at 550 messages and loading_more does not spin or loop
        assert_eq!(app.messages.len(), 550);
        assert!(!snapshot.is_loading_more(folder_id));
        assert!(!snapshot.begin_load_more(folder_id));

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod body_fetch_queue_tests {
    use super::*;
    use tokio::sync::{oneshot, Notify};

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
        let path = std::env::temp_dir().join(format!(
            "imt-body-cache-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Db::open(&path).await.unwrap());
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use imt_core::{
        Address, AuthMethod, Folder, FolderRole, ImapConfig, Message, MessageHeaders, MessageId,
        SmtpConfig, Tls, Uid,
    };
    use imt_tui::DataSource;

    async fn temp_db() -> (std::path::PathBuf, Arc<Db>) {
        let path = std::env::temp_dir().join(format!(
            "imt-ds-test-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Arc::new(Db::open(&path).await.unwrap());
        (path, db)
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

    fn folder(account_id: AccountId, path: &str, role: FolderRole) -> Folder {
        Folder {
            id: FolderId::new(),
            account_id,
            path: path.into(),
            name: path.into(),
            role,
            uid_validity: 1,
            uid_next: 2,
            message_count: 1,
            unread_count: 0,
        }
    }

    fn envelope(account_id: AccountId, folder_id: FolderId) -> Message {
        Message {
            id: MessageId::new(),
            account_id,
            folder_id,
            thread_id: None,
            uid: Uid(1),
            headers: MessageHeaders {
                rfc_message_id: Some("<1@x>".into()),
                in_reply_to: None,
                references: vec![],
                from: vec![Address {
                    name: None,
                    email: "a@b.com".into(),
                }],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "s".into(),
                date: Utc::now(),
            },
            flags: vec![],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: "s".into(),
            internal_date: Utc::now(),
        }
    }

    async fn given_inbox_message_with_junk() -> (
        std::path::PathBuf,
        SyncDataSource,
        mpsc::UnboundedReceiver<Command>,
        MessageId,
        FolderId,
    ) {
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let account = sample_account();
        let inbox = folder(account.id, "INBOX", FolderRole::Inbox);
        let junk = folder(account.id, "Spam", FolderRole::Junk);
        let msg = envelope(account.id, inbox.id);
        let msg_id = msg.id;
        let inbox_id = inbox.id;
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account
                .insert(account.id, vec![inbox, junk]);
            s.messages_by_folder.insert(inbox_id, vec![msg]);
        });
        let (tx, rx) = mpsc::unbounded_channel();
        (path, SyncDataSource::new(snapshot, db, tx), rx, msg_id, inbox_id)
    }

    #[tokio::test]
    async fn mark_as_spam_without_junk_errors_and_queues_nothing() {
        // Given: an account with no Junk folder
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let account = sample_account();
        let inbox = folder(account.id, "INBOX", FolderRole::Inbox);
        let msg = envelope(account.id, inbox.id);
        let msg_id = msg.id;
        let inbox_id = inbox.id;
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account
                .insert(account.id, vec![inbox]);
            s.messages_by_folder.insert(inbox_id, vec![msg]);
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ds = SyncDataSource::new(snapshot, db, tx);

        // When: mark as spam runs
        let err = ds.mark_as_spam(msg_id).expect_err("should fail without junk");

        // Then: explicit error, message stays, no engine commands queued
        assert!(err.to_string().contains("No Junk"));
        let still = ds.messages(inbox_id);
        assert_eq!(still.len(), 1);
        assert!(!still[0].is_spam());
        assert!(rx.try_recv().is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn mark_as_spam_queues_set_flag_then_move() {
        // Given: inbox message and Junk folder
        let (path, ds, mut rx, msg_id, _inbox) = given_inbox_message_with_junk().await;

        // When: mark as spam runs
        ds.mark_as_spam(msg_id).expect("mark as spam");

        // Then: SetFlag($Junk) then Move, in that order
        let first = rx.try_recv().expect("SetFlag command");
        match first {
            Command::SetFlag {
                message_id,
                flag,
                add: true,
            } => {
                assert_eq!(message_id, msg_id);
                assert_eq!(flag, Flag::spam());
            }
            _ => panic!("expected SetFlag first"),
        }
        let second = rx.try_recv().expect("Move command");
        match second {
            Command::Move { message_id, .. } => assert_eq!(message_id, msg_id),
            _ => panic!("expected Move second"),
        }
        assert!(rx.try_recv().is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn mark_as_spam_closed_channel_does_not_leave_local_spam_flag() {
        // Given: inbox message, Junk folder, and a closed engine channel
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let account = sample_account();
        let inbox = folder(account.id, "INBOX", FolderRole::Inbox);
        let junk = folder(account.id, "Spam", FolderRole::Junk);
        let msg = envelope(account.id, inbox.id);
        let msg_id = msg.id;
        let inbox_id = inbox.id;
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account
                .insert(account.id, vec![inbox, junk]);
            s.messages_by_folder.insert(inbox_id, vec![msg]);
        });
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx); // close channel
        let ds = SyncDataSource::new(snapshot, db, tx);

        // When: mark as spam runs
        let err = ds.mark_as_spam(msg_id).expect_err("should fail when channel closed");

        // Then: error returned and local message is not left marked spam in place
        assert!(err.to_string().contains("channel closed"));
        let still = ds.messages(inbox_id);
        assert_eq!(still.len(), 1);
        assert!(
            !still[0].is_spam(),
            "must not leave $Junk on the local message after a failed enqueue"
        );
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use imt_core::{Address, DraftId, DraftKind};

    struct StatusHarness {
        snapshot: Snapshot,
        command_queue: Arc<Mutex<VecDeque<&'static str>>>,
        body_queue: BodyFetchQueue,
    }

    fn given_harness_with_status(status: &str) -> StatusHarness {
        let snapshot = Snapshot::new();
        snapshot.set_status(status);
        StatusHarness {
            snapshot,
            command_queue: Arc::new(Mutex::new(VecDeque::new())),
            body_queue: BodyFetchQueue::new(),
        }
    }

    fn current_status(h: &StatusHarness) -> String {
        let base = h.snapshot.read(|s| s.status.clone());
        let cmds = h.command_queue.lock().unwrap();
        format_status(&base, &cmds, h.body_queue.pending_count())
    }

    fn when_body_fetch_queued(h: &StatusHarness, id: MessageId) {
        h.body_queue.enqueue(id);
    }

    async fn when_worker_claims_body(h: &StatusHarness) -> MessageId {
        h.body_queue.next().await.expect("queued body fetch")
    }

    fn when_body_fetch_completes(h: &StatusHarness, id: MessageId) {
        h.body_queue.complete(id);
    }

    fn when_command_queued(h: &StatusHarness, cmd: &Command) {
        h.command_queue.lock().unwrap().push_back(cmd.status_label());
    }

    fn when_command_finishes(h: &StatusHarness) {
        CommandGuard { queue: &h.command_queue };
    }

    fn then_status_is(h: &StatusHarness, expected: &str) {
        assert_eq!(current_status(h), expected);
    }

    fn sample_draft() -> Draft {
        let now = chrono::Utc::now();
        Draft {
            id: DraftId::new(),
            account_id: AccountId::new(),
            kind: DraftKind::New,
            in_reply_to: None,
            from: Address::new("alice@example.com"),
            to: vec![Address::new("bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "hi".to_string(),
            body_text: "hello".to_string(),
            attachments: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn body_fetch_transitions_from_idle_to_fetching_and_back_to_idle() {
        // Verifies that a queued/in-flight FetchBody shows "fetching body" instead of "idle",
        // shows "fetching (2)" when another fetch replaces pending while one is in flight,
        // and returns to "idle" once drained.
        let h = given_harness_with_status("idle");
        let (msg1, msg2) = (MessageId::new(), MessageId::new());

        when_body_fetch_queued(&h, msg1);
        then_status_is(&h, "fetching body");

        let claimed1 = when_worker_claims_body(&h).await;
        assert_eq!(claimed1, msg1);
        then_status_is(&h, "fetching body");

        when_body_fetch_queued(&h, msg2);
        then_status_is(&h, "fetching (2)");

        when_body_fetch_completes(&h, msg1);
        then_status_is(&h, "fetching body");

        let claimed2 = when_worker_claims_body(&h).await;
        assert_eq!(claimed2, msg2);
        when_body_fetch_completes(&h, msg2);
        then_status_is(&h, "idle");
    }

    #[tokio::test]
    async fn sync_finishing_during_body_fetch_keeps_fetching_until_done() {
        // Verifies that SyncFinished while a FetchBody is active transitions from
        // "syncing · fetching body" to "fetching body", returning to "idle" only after completion.
        let h = given_harness_with_status("syncing");
        let msg = MessageId::new();

        when_body_fetch_queued(&h, msg);
        then_status_is(&h, "syncing · fetching body");

        h.snapshot.set_status("idle");
        then_status_is(&h, "fetching body");

        let _ = when_worker_claims_body(&h).await;
        when_body_fetch_completes(&h, msg);
        then_status_is(&h, "idle");
    }

    #[test]
    fn non_idle_connection_statuses_are_preserved_during_body_fetch() {
        // Verifies that "connecting" and "disconnected: ..." are preserved alongside active fetches
        // and restored once the fetch finishes.
        for base in ["connecting", "disconnected: connection reset"] {
            let h = given_harness_with_status(base);
            when_body_fetch_queued(&h, MessageId::new());
            then_status_is(&h, &format!("{base} · fetching body"));
        }
    }

    #[test]
    fn queued_non_fetch_commands_show_active_status_without_duplicating_syncing() {
        // Verifies that queued send/move/flag/refresh commands reflect active work and clear via CommandGuard.
        let h = given_harness_with_status("idle");

        when_command_queued(&h, &Command::Send(sample_draft()));
        then_status_is(&h, "sending");
        when_command_finishes(&h);
        then_status_is(&h, "idle");

        when_command_queued(&h, &Command::Move { message_id: MessageId::new(), dest_folder: FolderId::new() });
        when_command_queued(&h, &Command::SetFlag { message_id: MessageId::new(), flag: Flag::Seen, add: true });
        then_status_is(&h, "moving (+1)");
        when_command_finishes(&h);
        when_command_finishes(&h);
        then_status_is(&h, "idle");

        h.snapshot.set_status("syncing");
        when_command_queued(&h, &Command::SyncAll);
        then_status_is(&h, "syncing");
    }

    #[tokio::test]
    async fn body_fetch_loop_clears_status_after_fetch_completes() {
        // Verifies that run_body_fetch_loop drains pending fetches back to "idle".
        let h = given_harness_with_status("idle");
        let msg = MessageId::new();

        when_body_fetch_queued(&h, msg);
        then_status_is(&h, "fetching body");

        h.body_queue.close();
        run_body_fetch_loop(h.body_queue.clone(), |_| async {}).await;
        then_status_is(&h, "idle");
    }
}

