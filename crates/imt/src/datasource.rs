//! Adapter that exposes the live `SyncEngine` + `Snapshot` as the TUI's `DataSource`.

use std::collections::HashSet;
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
use tokio::sync::mpsc;

use crate::snapshot::Snapshot;

/// Asynchronous commands posted from the sync `DataSource` to a worker that
/// owns the `SyncEngine`. Fire-and-forget; results land via `SyncEvent`s.
pub enum Command {
    AddAccount { account: Account, password: String, oauth_exchange: Option<imt_sync::engine::OAuthExchange> },
    UpdateAccount { account: Account, password: Option<String> },
    DeleteAccount { id: AccountId },
    SaveDraft(Draft),
    Send(Draft),
    FetchBody(MessageId),
    SetFlag { message_id: MessageId, flag: Flag, add: bool },
    SyncFolder { account: AccountId, folder: FolderId },
    SyncAccount { account: AccountId },
    SyncAll,
    Move { message_id: MessageId, dest_folder: FolderId },
    EmptyTrash { folder: FolderId },
}

/// Sync-trait adapter the TUI talks to. Network writes enqueue a `Command`;
/// local SQLite pagination runs immediately on a spawned task so it never
/// stalls behind queued IMAP `FetchBody` / `SyncFolder` jobs.
#[derive(Clone)]
pub struct SyncDataSource {
    pub snapshot: Snapshot,
    pub db: Arc<Db>,
    pub rt: tokio::runtime::Handle,
    pub commands: mpsc::UnboundedSender<Command>,
    pub in_flight_bodies: Arc<Mutex<HashSet<MessageId>>>,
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
            in_flight_bodies: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn trash_for(&self, message: MessageId) -> anyhow::Result<FolderId> {
        self.snapshot
            .read(|s| {
                s.messages_by_folder
                    .iter()
                    .find(|(_, msgs)| msgs.iter().any(|m| m.id == message))
                    .and_then(|(_fid, msgs)| msgs.iter().find(|m| m.id == message).map(|m| m.account_id))
                    .and_then(|aid| s.folders_by_account.get(&aid))
                    .and_then(|fs| fs.iter().find(|f| f.role == FolderRole::Trash).map(|f| f.id))
            })
            .ok_or_else(|| {
                anyhow::anyhow!("No Trash folder configured - cannot delete. Move to a folder instead.")
            })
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
        let cached = self.snapshot.get_body(message);
        if cached.is_some() {
            return cached;
        }
        let mut inflight = self.in_flight_bodies.lock().unwrap();
        if inflight.insert(message) {
            let _ = self.commands.send(Command::FetchBody(message));
        }
        None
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
        self.commands.send(Command::SaveDraft(draft.clone()))
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
        Ok(())
    }

    fn send(&self, draft: &Draft) -> Result<()> {
        self.commands.send(Command::Send(draft.clone()))
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
        Ok(())
    }

    fn mark_read(&self, message: MessageId) {
        self.snapshot.mark_local_read(message);
        let _ = self.commands.send(Command::SetFlag { message_id: message, flag: Flag::Seen, add: true });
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
        let _ = self.commands.send(Command::SetFlag { message_id: message, flag: Flag::Seen, add: seen });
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
        let _ = self.commands.send(Command::SetFlag { message_id: message, flag: Flag::Flagged, add: desired });
    }

    fn move_message(&self, message: MessageId, dest_folder: FolderId) -> anyhow::Result<()> {
        // Send the engine command first; if the channel is closed we abort
        // without mutating the snapshot, so the UI stays consistent.
        self.commands
            .send(Command::Move { message_id: message, dest_folder })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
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
        self.commands
            .send(Command::EmptyTrash { folder })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
        Ok(())
    }

    fn delete_message(&self, message: MessageId) -> anyhow::Result<()> {
        let dest = self.trash_for(message)?;
        self.move_message(message, dest)
    }

    fn mark_as_spam(&self, message: MessageId) -> anyhow::Result<()> {
        let trash_id = self.trash_for(message)?;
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
        let _ = self.commands.send(Command::SetFlag {
            message_id: message,
            flag: Flag::spam(),
            add: true,
        });
        self.move_message(message, trash_id)
    }

    fn search(&self, query: &str) -> Vec<MessageId> {
        let q = query.to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        self.snapshot.read(|s| {
            let mut out = Vec::new();
            for msgs in s.messages_by_folder.values() {
                for m in msgs {
                    let hay = format!(
                        "{} {} {}",
                        m.headers.subject,
                        m.headers.from.iter().map(|a| a.format()).collect::<Vec<_>>().join(" "),
                        m.snippet
                    );
                    if hay.to_lowercase().contains(&q) {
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
        self.commands.send(Command::AddAccount { account, password, oauth_exchange })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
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
        self.commands
            .send(Command::UpdateAccount { account, password })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
        Ok(())
    }

    fn delete_account(&self, id: AccountId) -> Result<()> {
        self.snapshot.write(|s| {
            s.accounts.retain(|a| a.id != id);
            s.folders_by_account.remove(&id);
        });
        self.commands
            .send(Command::DeleteAccount { id })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
        Ok(())
    }

    fn status(&self) -> String {
        self.snapshot.read(|s| s.status.clone())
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
        let _ = self.commands.send(cmd);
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

/// Handle commands by dispatching to the `SyncEngine`. Runs until the
/// command channel is closed.
pub async fn command_worker(
    engine: Arc<SyncEngine>,
    db: Arc<Db>,
    snapshot: Snapshot,
    in_flight_bodies: Arc<Mutex<HashSet<MessageId>>>,
    mut rx: mpsc::UnboundedReceiver<Command>,
) {
    while let Some(cmd) = rx.recv().await {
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
            Command::FetchBody(mid) => {
                match engine.fetch_body(mid).await {
                    Ok(body) => snapshot.put_body(mid, body),
                    Err(e) => snapshot.push_notification(format!("Fetch body failed: {}", e)),
                }
                in_flight_bodies.lock().unwrap().remove(&mid);
            }
            Command::SyncFolder { account, folder } => {
                if let Err(e) = engine.sync_folder(account, folder).await {
                    snapshot.push_notification(format!("Sync failed: {}", e));
                }
            }
            Command::SyncAccount { account } => {
                let folders = snapshot.read(|s| {
                    s.folders_by_account
                        .get(&account)
                        .cloned()
                        .unwrap_or_default()
                });
                for f in folders.into_iter().filter(|f| imt_net::is_bulk_sync_folder(&f.path)) {
                    if let Err(e) = engine.sync_folder(account, f.id).await {
                        snapshot.push_notification(format!("Sync failed: {}", e));
                    }
                }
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
                for (aid, f) in folders
                    .into_iter()
                    .filter(|(_, f)| imt_net::is_bulk_sync_folder(&f.path))
                {
                    if let Err(e) = engine.sync_folder(aid, f.id).await {
                        snapshot.push_notification(format!("Sync failed: {}", e));
                    }
                }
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

