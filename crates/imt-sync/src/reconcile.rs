//! Reconcile local message rows against UIDs still present on the server.

use imt_core::{AccountId, FolderId, SyncEvent, Uid};
use imt_net::backend::MailBackend;
use imt_store::{AccountRepo, Db, FolderRepo, MessageRepo};
use tokio::sync::mpsc;

use crate::error::Result;
use crate::purge::apply_uid_purge;
use crate::uid_window::INITIAL_SYNC_UID_WINDOW;

/// Probe one page and return the inclusive upper bound for the next older page.
pub(crate) async fn reconcile_page<B: MailBackend>(
    backend: &mut B,
    msg_repo: &MessageRepo<'_>,
    folder_id: FolderId,
    folder_path: &str,
    keep_on_server: bool,
    upper: u32,
    tx: &mpsc::UnboundedSender<SyncEvent>,
) -> Result<Option<u32>> {
    let local = msg_repo
        .uid_state_page(folder_id, upper, INITIAL_SYNC_UID_WINDOW)
        .await?;
    let Some(oldest) = local.last() else {
        return Ok(None);
    };
    let next =
        (local.len() == INITIAL_SYNC_UID_WINDOW as usize && oldest.uid > 1).then(|| oldest.uid - 1);
    let probe: Vec<u32> = local.iter().map(|s| s.uid).collect();
    let server = backend.existing_uids(folder_path, &probe).await?;
    for uid in apply_uid_purge(msg_repo, folder_id, &local, &server, keep_on_server).await? {
        let _ = tx.send(SyncEvent::MessageRemoved {
            folder_id,
            uid: Uid(uid),
        });
    }
    Ok(next)
}

/// Use the same account session and purge policy as the foreground sync.
pub(crate) async fn reconcile_history<B: MailBackend>(
    db: &Db,
    backend: &mut B,
    account: AccountId,
    folder_id: FolderId,
    upper: u32,
    tx: &mpsc::UnboundedSender<SyncEvent>,
) -> Result<()> {
    let folders = FolderRepo::new(db.pool());
    let folder = folders.get(folder_id).await?;
    let keep = AccountRepo::new(db.pool())
        .get(account)
        .await?
        .keep_on_server;
    let next = reconcile_page(
        backend,
        &MessageRepo::new(db.pool()),
        folder_id,
        &folder.path,
        keep,
        upper,
        tx,
    )
    .await?;
    folders.advance_reconcile(folder_id, upper, next).await?;
    Ok(())
}
