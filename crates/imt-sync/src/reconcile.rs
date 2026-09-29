//! Reconcile local message rows against UIDs still present on the server.

use imt_core::{FolderId, SyncEvent, Uid};
use imt_net::backend::MailBackend;
use imt_store::MessageRepo;
use tokio::sync::mpsc;

use crate::error::Result;
use crate::purge::apply_uid_purge;

/// Drop local envelopes whose UIDs are gone on the server (with keep-on-server archive exception).
///
/// Emits `MessageRemoved` for each purged UID. Caller should refresh folder counts afterward.
pub async fn reconcile_vanished_uids<B: MailBackend>(
    backend: &mut B,
    msg_repo: &MessageRepo<'_>,
    folder_id: FolderId,
    folder_path: &str,
    keep_on_server: bool,
    tx: &mpsc::UnboundedSender<SyncEvent>,
) -> Result<Vec<u32>> {
    let local = msg_repo.list_uid_states(folder_id).await?;
    if local.is_empty() {
        return Ok(Vec::new());
    }
    let probe: Vec<u32> = local.iter().map(|s| s.uid).collect();
    let server_uids = backend.existing_uids(folder_path, &probe).await?;
    let purged = apply_uid_purge(msg_repo, folder_id, &local, &server_uids, keep_on_server).await?;
    for uid in &purged {
        let _ = tx.send(SyncEvent::MessageRemoved {
            folder_id,
            uid: Uid(*uid),
        });
    }
    Ok(purged)
}
