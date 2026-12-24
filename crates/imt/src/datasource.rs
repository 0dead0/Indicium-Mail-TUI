//! Adapter that exposes the live `SyncEngine` + `Snapshot` as the TUI's `DataSource`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use imt_core::{
    Account, AccountId, Draft, Flag, Folder, FolderId, FolderRole, Message, MessageBody, MessageId,
    NewAccountForm,
};

use imt_store::{Db, DraftRepo, MessageRepo, SearchRepo};
use imt_sync::SyncEngine;
use imt_tui::DataSource;
use tokio::sync::mpsc;

use crate::body_fetch::BodyFetchQueue;
use crate::snapshot::Snapshot;
use crate::status::{format_status, CommandGuard};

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
    SyncFolderBackground { account: AccountId, folder: FolderId },
    SyncAccount { account: AccountId },
    SyncAll,
    Move { message_id: MessageId, dest_folder: FolderId },
    EmptyTrash { folder: FolderId },
}

impl Command {
    pub(crate) fn status_label(&self) -> &'static str {
        match self {
            Command::AddAccount { .. } => "adding account",
            Command::UpdateAccount { .. } => "updating account",
            Command::DeleteAccount { .. } => "deleting account",
            Command::SaveDraft(_) => "saving draft",
            Command::Send(_) => "sending",
            Command::SetFlag { .. } => "updating",
            Command::SyncFolder { .. }
            | Command::SyncFolderBackground { .. }
            | Command::SyncAccount { .. }
            | Command::SyncAll => "syncing",
            Command::Move { .. } => "moving",
            Command::EmptyTrash { .. } => "emptying trash",
        }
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

    /// Execute a short read-only SQLite future synchronously from the TUI thread,
    /// working safely under multi-thread runtimes, current-thread test runtimes,
    /// and plain sync threads.
    fn block_on_db<F, T>(&self, fut: F) -> T
    where
        F: std::future::Future<Output = T> + Send,
        T: Send,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle)
                if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| handle.block_on(fut))
            }
            Ok(_) => std::thread::scope(|s| {
                s.spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("sqlite search runtime")
                        .block_on(fut)
                })
                .join()
                .expect("sqlite search thread")
            }),
            Err(_) => self.rt.block_on(fut),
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
        let loaded = self.snapshot.read(|s| {
            s.messages_by_folder.values().flatten()
                .find(|m| m.id == message).map(|m| m.account_id)
        });
        let account = match loaded {
            Some(id) => id,
            None => self.block_on_db(MessageRepo::new(self.db.pool()).get(message))?.account_id,
        };
        self.snapshot.read(|s| {
            s.folders_by_account.get(&account)?
                .iter().find(|f| f.role == role).map(|f| f.id)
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
        folders.sort_by_key(|f| (f.role.sort_key(), f.name.to_lowercase()));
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

    fn folder_unread_count(&self, folder: FolderId) -> Option<u32> {
        self.snapshot.read(|s| {
            let msgs = s.messages_by_folder.get(&folder)?;
            if msgs.is_empty() {
                None
            } else {
                Some(msgs.iter().filter(|m| m.is_unread()).count() as u32)
            }
        })
    }

    fn message_body(&self, message: MessageId) -> Option<MessageBody> {
        self.snapshot.get_body(message)
    }

    fn search_revision(&self) -> u64 {
        self.snapshot.read(|s| s.search_revision)
    }

    fn snapshot_revision(&self) -> u64 {
        self.snapshot.read(|s| s.revision)
    }

    fn stored_search_body(&self, message: MessageId) -> Option<MessageBody> {
        let body = self.block_on_db(MessageRepo::new(self.db.pool()).get(message)).ok()?.body?;
        self.snapshot.put_body(message, body.clone());
        Some(body)
    }

    fn request_body(&self, message: MessageId) {
        if self.snapshot.get_body(message).is_some() {
            return;
        }
        self.body_fetch_queue.enqueue(message);
    }

    fn is_body_fetch_in_flight(&self, message: MessageId) -> bool {
        self.body_fetch_queue.is_in_flight(message)
    }

    fn thread(&self, message: MessageId) -> Vec<Message> {
        // Gather messages across all loaded folders so replies in Sent (etc.)
        // group with the original, cloning only the matching conversation.
        self.snapshot.read(|s| {
            imt_tui::thread::collect_thread_refs(s.messages_by_folder.values().flatten(), message)
                .into_iter()
                .cloned()
                .collect()
        })
    }

    fn thread_count(&self, message: MessageId) -> usize {
        self.snapshot.read(|s| {
            imt_tui::thread::count_thread(s.messages_by_folder.values().flatten(), message)
        })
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
        self.snapshot.set_local_flag(message, &Flag::Seen, seen);
        let _ = self.enqueue_command(Command::SetFlag { message_id: message, flag: Flag::Seen, add: seen });
    }

    fn set_flagged(&self, message: MessageId, desired: bool) {
        self.snapshot.set_local_flag(message, &Flag::Flagged, desired);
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
        // Enqueue before mutating the snapshot so a closed channel cannot wipe
        // local trash state without an engine command.
        self.enqueue_command(Command::EmptyTrash { folder })?;
        self.snapshot.write(|s| {
            s.messages_by_folder.insert(folder, Vec::new());
            for fs in s.folders_by_account.values_mut() {
                if let Some(f) = fs.iter_mut().find(|f| f.id == folder) {
                    f.message_count = 0;
                    f.unread_count = 0;
                }
            }
        });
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
        self.snapshot.set_local_flag(message, &Flag::spam(), true);
        self.move_message(message, junk_id)
    }

    fn mark_as_not_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let inbox_id = self.folder_role_for(message, FolderRole::Inbox)?;
        // Enqueue before mutating the snapshot so a closed channel cannot clear
        // the local $Junk flag without an engine command.
        self.enqueue_command(Command::SetFlag {
            message_id: message,
            flag: Flag::spam(),
            add: false,
        })?;
        self.snapshot.set_local_flag(message, &Flag::spam(), false);
        self.move_message(message, inbox_id)
    }

    fn search(&self, query: &str) -> Vec<MessageId> {
        let db = self.db.clone();
        let query = query.to_string();
        self.block_on_db(async move {
            SearchRepo::new(db.pool())
                .query(None, &query, u32::MAX)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("sqlite FTS search failed: {e}");
                    Vec::new()
                })
        })
    }

    fn search_messages(
        &self,
        account: Option<AccountId>,
        folder: Option<FolderId>,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Vec<Message> {
        let db = self.db.clone();
        let query = query.to_string();
        self.block_on_db(async move {
            SearchRepo::new(db.pool())
                .query_messages(account, folder, &query, limit, offset)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("sqlite FTS search_messages failed: {e}");
                    Vec::new()
                })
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

    fn refresh_background(&self, account: Option<AccountId>, folder: Option<FolderId>) {
        let cmd = match (account, folder) {
            (Some(a), Some(f)) => Command::SyncFolderBackground { account: a, folder: f },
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

/// Detach a `SyncFolder` reply receiver so errors surface as notifications without blocking the worker.
fn detach_sync_reply(
    snapshot: Snapshot,
    reply_rx: tokio::sync::oneshot::Receiver<imt_sync::Result<()>>,
) {
    tokio::spawn(async move {
        match reply_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => snapshot.push_notification(format!("Sync failed: {e}")),
            Err(_) => {}
        }
    });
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
                    Ok((_outcome, Some(reply_rx))) => detach_sync_reply(snapshot.clone(), reply_rx),
                    Ok((_, None)) => {} // non-selectable skip
                    Err(e) => snapshot.push_notification(format!("Sync failed: {e}")),
                }
            }
            Command::SyncFolderBackground { account, folder } => {
                // Auto-refresh runs in the Background lane so FetchBody and manual actions run first.
                match engine.enqueue_sync_folder_background(account, folder).await {
                    Ok(reply_rx) => detach_sync_reply(snapshot.clone(), reply_rx),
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
    use crate::test_fixtures::{sample_account, sample_folder, sample_message, temp_db};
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
        let (path, db) = temp_db("imt-e2e-pagination").await;
        let pool = db.pool();

        let account = sample_account();
        AccountRepo::new(pool).upsert(&account).await.unwrap();

        let folder = sample_folder(account.id, "INBOX", FolderRole::Inbox, count + 1, count, count);
        FolderRepo::new(pool).upsert(&folder).await.unwrap();

        let repo = MessageRepo::new(pool);
        for i in 1..=count {
            let msg = sample_message(account.id, folder.id, i, (i as i64) * 60);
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
mod tests {
    use super::*;
    use crate::test_fixtures::{
        sample_account, sample_folder, sample_message, temp_db as fixture_temp_db,
    };
    use imt_core::{Folder, FolderRole, Message, MessageId};
    use imt_tui::DataSource;

    async fn temp_db() -> (std::path::PathBuf, Arc<Db>) {
        fixture_temp_db("imt-ds-test").await
    }

    fn folder(account_id: AccountId, path: &str, role: FolderRole) -> Folder {
        sample_folder(account_id, path, role, 2, 1, 0)
    }

    fn envelope(account_id: AccountId, folder_id: FolderId) -> Message {
        sample_message(account_id, folder_id, 1, 0)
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

    #[tokio::test]
    async fn mark_as_not_spam_closed_channel_does_not_clear_local_spam_flag() {
        // Given: a spam-flagged message in Junk, an Inbox folder, and a closed engine channel
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let account = sample_account();
        let inbox = folder(account.id, "INBOX", FolderRole::Inbox);
        let junk = folder(account.id, "Spam", FolderRole::Junk);
        let mut msg = envelope(account.id, junk.id);
        msg.flags.push(Flag::spam());
        let msg_id = msg.id;
        let junk_id = junk.id;
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account
                .insert(account.id, vec![inbox, junk]);
            s.messages_by_folder.insert(junk_id, vec![msg]);
        });
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let ds = SyncDataSource::new(snapshot, db, tx);

        // When: mark_as_not_spam runs
        let err = ds
            .mark_as_not_spam(msg_id)
            .expect_err("should fail when channel closed");

        // Then: error is returned and local message retains its $Junk flag in Junk
        assert!(err.to_string().contains("channel closed"));
        let still = ds.messages(junk_id);
        assert_eq!(still.len(), 1);
        assert!(
            still[0].is_spam(),
            "must not clear $Junk locally after a failed enqueue"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn empty_trash_closed_channel_preserves_local_trash_messages() {
        // Given: a Trash folder with a message and a closed engine channel
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let account = sample_account();
        let trash = folder(account.id, "Trash", FolderRole::Trash);
        let msg = envelope(account.id, trash.id);
        let trash_id = trash.id;
        snapshot.write(|s| {
            s.accounts = vec![account.clone()];
            s.folders_by_account.insert(account.id, vec![trash]);
            s.messages_by_folder.insert(trash_id, vec![msg]);
        });
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let ds = SyncDataSource::new(snapshot, db, tx);

        // When: empty_trash runs on the closed channel
        let err = ds
            .empty_trash(trash_id)
            .expect_err("should fail when channel closed");

        // Then: error is returned and local Trash messages remain intact
        assert!(err.to_string().contains("channel closed"));
        assert_eq!(ds.messages(trash_id).len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn refresh_background_enqueues_background_sync_folder_command() {
        // Given: a SyncDataSource wired to an engine command channel
        let (path, db) = temp_db().await;
        let snapshot = Snapshot::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ds = SyncDataSource::new(snapshot, db, tx);
        let acc = AccountId::new();
        let fld = FolderId::new();

        // When: refresh_background and manual refresh are called for the same folder
        ds.refresh_background(Some(acc), Some(fld));
        ds.refresh(Some(acc), Some(fld));

        // Then: auto-refresh enqueues SyncFolderBackground and manual refresh enqueues SyncFolder
        assert!(matches!(
            rx.try_recv().unwrap(),
            Command::SyncFolderBackground { account, folder } if account == acc && folder == fld
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Command::SyncFolder { account, folder } if account == acc && folder == fld
        ));
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod e2e_fts_search_tests {
    use super::*;
    use crate::snapshot::MESSAGE_PAGE_SIZE;
    use crate::test_fixtures::{sample_account, sample_folder, sample_message, temp_db};
    use imt_core::{FolderId, FolderRole, MessageBody, MessageId};
    use imt_store::{AccountRepo, FolderRepo, MessageRepo};
    use imt_tui::keymap::{Focus, KeyAction, Mode};
    use imt_tui::{App, DataSource};
    use tokio::sync::mpsc;

    struct OldMailSearchFixture {
        path: std::path::PathBuf,
        cmd_rx: mpsc::UnboundedReceiver<Command>,
        data: SyncDataSource,
        account_id: AccountId,
        inbox_id: FolderId,
        sent_id: FolderId,
        trash_id: FolderId,
        junk_id: FolderId,
        old_inbox_id: MessageId,
        old_sent_id: MessageId,
    }

    impl Drop for OldMailSearchFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    async fn given_mailbox_with_hits_outside_500_window() -> OldMailSearchFixture {
        let total_inbox = MESSAGE_PAGE_SIZE + 50;
        let (path, db) = temp_db("imt-e2e-fts-search").await;
        let pool = db.pool();

        let account = sample_account();
        AccountRepo::new(pool).upsert(&account).await.unwrap();

        let inbox = sample_folder(
            account.id,
            "INBOX",
            FolderRole::Inbox,
            total_inbox + 1,
            total_inbox,
            0,
        );
        let sent = sample_folder(account.id, "Sent", FolderRole::Sent, 10, 1, 0);
        FolderRepo::new(pool).upsert(&inbox).await.unwrap();
        FolderRepo::new(pool).upsert(&sent).await.unwrap();
        let trash = sample_folder(account.id, "Trash", FolderRole::Trash, 1, 0, 0);
        let junk = sample_folder(account.id, "Junk", FolderRole::Junk, 1, 0, 0);
        FolderRepo::new(pool).upsert(&trash).await.unwrap();
        FolderRepo::new(pool).upsert(&junk).await.unwrap();

        let repo = MessageRepo::new(pool);

        // UID 1 is the oldest message in INBOX (outside the 500 most recent messages).
        let mut old_inbox = sample_message(account.id, inbox.id, 1, 60);
        old_inbox.flags.push(Flag::Flagged);
        old_inbox.headers.subject = "Order from playsklep Oct 2026".into();
        old_inbox.snippet = "playsklep order confirmation".into();
        repo.upsert_envelope(&old_inbox).await.unwrap();
        repo.set_body(
            old_inbox.id,
            &MessageBody {
                text_plain: Some("Thank you for shopping at playsklep!".into()),
                text_html: None,
                attachments: vec![],
            },
        )
        .await
        .unwrap();

        for i in 2..=total_inbox {
            let msg = sample_message(account.id, inbox.id, i, (i as i64) * 60);
            repo.upsert_envelope(&msg).await.unwrap();
        }

        // An old message in Sent with a unique token not present in INBOX.
        let mut old_sent = sample_message(account.id, sent.id, 1, 30);
        old_sent.headers.subject = "Sent invoice archivekey99".into();
        old_sent.snippet = "archivekey99 sent copy".into();
        repo.upsert_envelope(&old_sent).await.unwrap();
        repo.set_body(
            old_sent.id,
            &MessageBody {
                text_plain: Some("Sent body for archivekey99".into()),
                text_html: None,
                attachments: vec![],
            },
        )
        .await
        .unwrap();

        let snapshot = Snapshot::new();
        snapshot.hydrate_from_db(&db).await.unwrap();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let data = SyncDataSource::new(snapshot, db, cmd_tx);

        // Sanity: the 500-message RAM snapshot does not contain old_inbox.
        let loaded_inbox = data.messages(inbox.id);
        assert_eq!(loaded_inbox.len(), MESSAGE_PAGE_SIZE as usize);
        assert!(loaded_inbox.iter().all(|m| m.id != old_inbox.id));

        OldMailSearchFixture {
            path,
            cmd_rx,
            data,
            account_id: account.id,
            inbox_id: inbox.id,
            sent_id: sent.id,
            trash_id: trash.id,
            junk_id: junk.id,
            old_inbox_id: old_inbox.id,
            old_sent_id: old_sent.id,
        }
    }

    fn when_tui_searches(app: &mut App, query: &str) {
        app.set_search_query(query);
    }

    fn when_tui_opens_selected_search_hit(app: &mut App) {
        // First Enter leaves search editing mode (keeps filter); second Enter opens the message.
        app.dispatch(KeyAction::OpenMessage);
        app.dispatch(KeyAction::OpenMessage);
    }

    fn then_reader_shows_message_with_body(app: &App, expected_id: MessageId, expected_text: &str) {
        assert_eq!(app.focus, Focus::Reader);
        assert_eq!(app.current_message().map(|m| m.id), Some(expected_id));
        let body_text = app
            .current_body
            .as_ref()
            .and_then(|b| b.text_plain.as_deref())
            .unwrap_or("");
        assert!(
            body_text.contains(expected_text),
            "expected body to contain {expected_text:?}, got {body_text:?}"
        );
    }

    #[tokio::test]
    async fn sync_datasource_search_finds_message_outside_500_snapshot() {
        // Tests that SyncDataSource::search queries SQLite FTS5 instead of only the 500-message RAM snapshot.
        // Given: SQLite DB with 550 INBOX messages where UID 1 ("playsklep") is outside the 500-message RAM snapshot
        let fx = given_mailbox_with_hits_outside_500_window().await;

        // When: searching for "playsklep" via SyncDataSource
        let ids = fx.data.search("playsklep");

        // Then: the old message outside the 500-message snapshot is returned
        assert_eq!(ids, vec![fx.old_inbox_id]);
    }

    #[tokio::test]
    async fn tui_search_displays_and_opens_hit_outside_500_message_window() {
        // Tests that TUI `/` search finds, displays, selects, and opens a message older than the 500-message window.
        // Given: TUI App backed by SyncDataSource with UID 1 ("playsklep") outside the 500-message snapshot
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = App::new(Arc::new(fx.data.clone()));

        // When: user searches for "playsklep" and opens the matching row
        when_tui_searches(&mut app, "playsklep");
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].id, fx.old_inbox_id);
        when_tui_opens_selected_search_hit(&mut app);

        // Then: Reader displays the old message and its body
        then_reader_shows_message_with_body(&app, fx.old_inbox_id, "Thank you for shopping at playsklep!");
    }

    #[tokio::test]
    async fn tui_search_respects_folder_vs_account_scope_and_survives_tick() {
        // Tests that folder-scoped FTS5 search ignores hits in other folders, while account-scoped search shows them, survives tick(), and switches folder on open.
        // Given: TUI App with an old hit ("archivekey99") only in Sent
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = App::new(Arc::new(fx.data.clone()));
        assert_eq!(app.current_folder().map(|f| f.id), Some(fx.inbox_id));

        // When: searching for "archivekey99" while scoped to INBOX
        when_tui_searches(&mut app, "archivekey99");

        // Then: INBOX search returns no hits
        assert!(app.messages.is_empty());

        // When: clearing search, selecting the account header, searching again, ticking, and opening the hit
        app.dispatch(KeyAction::BackToList);
        app.sidebar_on_account = true;
        app.refresh_messages();
        when_tui_searches(&mut app, "archivekey99");
        app.tick();
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].id, fx.old_sent_id);
        when_tui_opens_selected_search_hit(&mut app);

        // Then: sidebar switches to Sent and Reader opens the old Sent message
        assert!(!app.sidebar_on_account);
        assert_eq!(app.current_folder().map(|f| f.id), Some(fx.sent_id));
        then_reader_shows_message_with_body(&app, fx.old_sent_id, "Sent body for archivekey99");
        assert_eq!(app.current_account().map(|a| a.id), Some(fx.account_id));
    }

    #[tokio::test]
    async fn tui_esc_clears_fts_search_and_restores_500_message_window() {
        // Tests that pressing Esc after an FTS5 search restores the standard 500-message folder list.
        // Given: TUI displaying a single old FTS5 hit outside the 500-message window
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = App::new(Arc::new(fx.data.clone()));
        when_tui_searches(&mut app, "playsklep");
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.mode, Mode::Search);

        // When: pressing Esc to clear search
        app.dispatch(KeyAction::BackToList);

        // Then: search mode closes and the 500-message INBOX window is restored
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.messages.len(), MESSAGE_PAGE_SIZE as usize);
    }

    fn given_search(fx: &OldMailSearchFixture, query: &str) -> App {
        let mut app = App::new(Arc::new(fx.data.clone()));
        when_tui_searches(&mut app, query);
        app
    }

    fn when_opening_last_hit(app: &mut App) {
        app.dispatch(KeyAction::OpenMessage);
        app.dispatch(KeyAction::Bottom);
        app.dispatch(KeyAction::Bottom);
        app.dispatch(KeyAction::OpenMessage);
    }

    #[tokio::test]
    async fn last_hit_on_second_page_is_readable() {
        // Given all 550 messages match by sender, with the oldest outside RAM.
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = given_search(&fx, "alice");
        assert_eq!(app.messages.len(), 500);
        // When navigating past the first page and opening the last hit.
        when_opening_last_hit(&mut app);
        // Then all hits are reachable once, including the oldest body.
        assert_eq!(app.search_results.len(), 550);
        assert_eq!(app.messages.len(), 550);
        then_reader_shows_message_with_body(&app, fx.old_inbox_id, "shopping");
    }

    #[tokio::test]
    async fn body_only_hit_loads_on_selection() {
        // Given "shopping" occurs only in the stored body outside RAM.
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = given_search(&fx, "shopping");
        // When the user opens the matching envelope.
        when_tui_opens_selected_search_hit(&mut app);
        // Then the reader shows the stored text without an IMAP request.
        then_reader_shows_message_with_body(&app, fx.old_inbox_id, "shopping");
        assert_eq!(fx.data.body_fetch_queue.pending(), None);
    }

    #[tokio::test]
    async fn uncached_old_hit_requests_body_and_displays_fetch_result() {
        // Given UID 2 is outside RAM and has no stored body.
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = given_search(&fx, "subject 2");
        let id = app.messages.last().unwrap().id;
        assert_eq!(app.messages.last().unwrap().uid.0, 2);
        // When the user opens that hit and the fetch worker returns its body.
        when_opening_last_hit(&mut app);
        assert_eq!(fx.data.body_fetch_queue.pending(), Some(id));
        fx.data.snapshot.put_body(id, MessageBody {
            text_plain: Some("Fetched over IMAP".into()),
            text_html: None,
            attachments: vec![],
        });
        app.tick();
        // Then the reader updates without reselecting the hit.
        then_reader_shows_message_with_body(&app, id, "Fetched over IMAP");
    }

    #[tokio::test]
    async fn old_hit_can_be_unstarred() {
        // Given a starred hit absent from the snapshot.
        let mut fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = given_search(&fx, "playsklep");
        // When the user toggles the star.
        app.dispatch(KeyAction::ToggleFlag);
        // Then both the row and queued write clear the flag.
        assert!(!app.current_message().unwrap().is_flagged());
        assert!(matches!(fx.cmd_rx.try_recv(), Ok(Command::SetFlag {
            message_id, flag: Flag::Flagged, add: false
        }) if message_id == fx.old_inbox_id));
    }

    #[tokio::test]
    async fn old_hit_uses_its_accounts_trash_and_junk() {
        // Given a hit absent from the snapshot and configured special folders.
        let mut fx = given_mailbox_with_hits_outside_500_window().await;
        let id = fx.old_inbox_id;
        // When requesting each action before the worker consumes commands.
        fx.data.delete_message(id).unwrap();
        fx.data.mark_as_spam(id).unwrap();
        // Then the commands target the correct message and folders.
        assert!(matches!(fx.cmd_rx.try_recv(), Ok(Command::Move {
            message_id, dest_folder
        }) if message_id == id && dest_folder == fx.trash_id));
        assert!(matches!(fx.cmd_rx.try_recv(), Ok(Command::SetFlag {
            message_id, flag, add: true
        }) if message_id == id && flag == Flag::spam()));
        assert!(matches!(fx.cmd_rx.try_recv(), Ok(Command::Move {
            message_id, dest_folder
        }) if message_id == id && dest_folder == fx.junk_id));
    }

    #[tokio::test]
    async fn removed_hit_disappears_even_when_the_snapshot_window_is_unchanged() {
        // Given a selected hit outside the loaded window.
        let fx = given_mailbox_with_hits_outside_500_window().await;
        let mut app = given_search(&fx, "playsklep");
        let uid = app.current_message().unwrap().uid;
        // When the move completes and the source folder publishes the removal.
        MessageRepo::new(fx.data.db.pool()).delete_by_uid(fx.inbox_id, uid).await.unwrap();
        let event = imt_core::SyncEvent::MessageRemoved { folder_id: fx.inbox_id, uid };
        fx.data.snapshot.apply_event(&fx.data.db, &event).await.unwrap();
        app.tick();
        // Then the obsolete result and preview are cleared.
        assert!(app.messages.is_empty());
        assert!(app.current_body.is_none());
    }
}
