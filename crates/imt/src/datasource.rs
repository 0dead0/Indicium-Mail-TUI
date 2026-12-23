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

/// Sync-trait adapter the TUI talks to. All write methods enqueue a `Command`.
#[derive(Clone)]
pub struct SyncDataSource {
    pub snapshot: Snapshot,
    pub commands: mpsc::UnboundedSender<Command>,
    pub in_flight_bodies: Arc<Mutex<HashSet<MessageId>>>,
}

impl SyncDataSource {
    pub fn new(snapshot: Snapshot, commands: mpsc::UnboundedSender<Command>) -> Self {
        Self {
            snapshot,
            commands,
            in_flight_bodies: Arc::new(Mutex::new(HashSet::new())),
        }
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
            msgs.sort_unstable_by(|a, b| b.internal_date.cmp(&a.internal_date));
            msgs
        })
    }

    fn message_body(&self, message: MessageId) -> Option<MessageBody> {
        if let Some(body) = self.cached_message_body(message) {
            return Some(body);
        }
        self.request_message_body(message);
        None
    }

    fn cached_message_body(&self, message: MessageId) -> Option<MessageBody> {
        self.snapshot.get_body(message)
    }

    fn request_message_body(&self, message: MessageId) {
        if self.snapshot.get_body(message).is_some() {
            return;
        }
        let mut inflight = self.in_flight_bodies.lock().unwrap();
        if inflight.insert(message) {
            let _ = self.commands.send(Command::FetchBody(message));
        }
    }

    fn is_body_fetch_in_flight(&self, message: MessageId) -> bool {
        self.in_flight_bodies.lock().unwrap().contains(&message)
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
        let junk_id = self.folder_role_for(message, FolderRole::Junk)?;
        // Enqueue before mutating the snapshot so a closed channel cannot leave
        // a local $Junk flag with no engine command.
        self.commands
            .send(Command::SetFlag {
                message_id: message,
                flag: Flag::spam(),
                add: true,
            })
            .map_err(|_| anyhow::anyhow!("engine channel closed"))?;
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
        let _ = self.commands.send(Command::SetFlag {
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
                    // Superseded / cancelled body fetches are silent (latest-wins + skim).
                    Err(imt_sync::SyncError::Cancelled) => {}
                    Err(e) => snapshot.push_notification(format!("Fetch body failed: {}", e)),
                }
                in_flight_bodies.lock().unwrap().remove(&mid);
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
mod tests {
    use super::*;
    use chrono::Utc;
    use imt_core::{
        Address, AuthMethod, Folder, FolderRole, ImapConfig, Message, MessageHeaders, MessageId,
        SmtpConfig, Tls, Uid,
    };
    use imt_tui::DataSource;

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

    fn given_inbox_message_with_junk() -> (SyncDataSource, mpsc::UnboundedReceiver<Command>, MessageId, FolderId) {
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
        (SyncDataSource::new(snapshot, tx), rx, msg_id, inbox_id)
    }

    #[test]
    fn mark_as_spam_without_junk_errors_and_queues_nothing() {
        // Given: an account with no Junk folder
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
        let ds = SyncDataSource::new(snapshot, tx);

        // When: mark as spam runs
        let err = ds.mark_as_spam(msg_id).expect_err("should fail without junk");

        // Then: explicit error, message stays, no engine commands queued
        assert!(err.to_string().contains("No Junk"));
        let still = ds.messages(inbox_id);
        assert_eq!(still.len(), 1);
        assert!(!still[0].is_spam());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mark_as_spam_queues_set_flag_then_move() {
        // Given: inbox message and Junk folder
        let (ds, mut rx, msg_id, _inbox) = given_inbox_message_with_junk();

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
    }

    #[test]
    fn mark_as_spam_closed_channel_does_not_leave_local_spam_flag() {
        // Given: inbox message, Junk folder, and a closed engine channel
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
        let ds = SyncDataSource::new(snapshot, tx);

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
    }
}

