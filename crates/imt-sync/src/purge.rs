//! Decide which local message UIDs to drop when they vanish on the IMAP server.

use std::collections::HashSet;

use imt_core::{FolderId, Uid};
use imt_store::{MessageRepo, UidBodyState};

/// UIDs that should be removed from the local store after a folder reconcile.
///
/// A local UID is purged when it is absent from `server_uids`, except local-only
/// archives: `keep_on_server == false` and the body is already downloaded.
pub fn uids_to_purge(
    local: &[UidBodyState],
    server_uids: &HashSet<u32>,
    keep_on_server: bool,
) -> Vec<u32> {
    local
        .iter()
        .filter(|m| {
            if server_uids.contains(&m.uid) {
                return false;
            }
            // Local-only archive after download-and-delete.
            if !keep_on_server && m.has_body {
                return false;
            }
            true
        })
        .map(|m| m.uid)
        .collect()
}

/// Delete local rows for UIDs selected by [`uids_to_purge`].
pub async fn apply_uid_purge(
    msg_repo: &MessageRepo<'_>,
    folder_id: FolderId,
    local: &[UidBodyState],
    server_uids: &HashSet<u32>,
    keep_on_server: bool,
) -> imt_store::Result<Vec<u32>> {
    let purged = uids_to_purge(local, server_uids, keep_on_server);
    for uid in &purged {
        msg_repo.delete_by_uid(folder_id, Uid(*uid)).await?;
    }
    Ok(purged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use imt_core::{
        Account, AccountId, Address, AuthMethod, Folder, FolderRole, ImapConfig, Message,
        MessageHeaders, MessageId, SmtpConfig, Tls,
    };
    use imt_store::{AccountRepo, Db, FolderRepo, MessageRepo};

    fn given_local(uids: &[(u32, bool)]) -> Vec<UidBodyState> {
        uids.iter()
            .map(|&(uid, has_body)| UidBodyState { uid, has_body })
            .collect()
    }

    fn given_server(uids: &[u32]) -> HashSet<u32> {
        uids.iter().copied().collect()
    }

    #[test]
    fn sync_removes_local_row_when_uid_gone_on_server() {
        // Given: local envelope for UID 18197 and server folder no longer has that UID
        let local = given_local(&[(18197, false)]);
        let server = given_server(&[]);

        // When: vanished-UID reconcile runs
        let purged = uids_to_purge(&local, &server, true);

        // Then: that message UID is selected for local removal
        assert_eq!(purged, vec![18197]);
    }

    #[test]
    fn sync_keeps_uids_still_present_on_server() {
        // Given: local envelopes for UIDs that still exist on the server
        let local = given_local(&[(100, false), (200, false)]);
        let server = given_server(&[100, 200]);

        // When: folder sync reconciles vanished UIDs
        let purged = uids_to_purge(&local, &server, true);

        // Then: those messages stay (nothing to purge)
        assert!(purged.is_empty());
    }

    #[test]
    fn keep_on_server_false_preserves_downloaded_local_archive() {
        // Given: keep_on_server=false, message has local body, UID already deleted on server by IMT
        let local = given_local(&[(50, true)]);
        let server = given_server(&[]);

        // When: vanished-UID reconcile runs
        let purged = uids_to_purge(&local, &server, false);

        // Then: local message with body remains
        assert!(purged.is_empty());
    }

    #[test]
    fn keep_on_server_true_purges_even_if_body_cached() {
        // Given: keep_on_server=true, message has local body, UID gone on server
        let local = given_local(&[(50, true)]);
        let server = given_server(&[]);

        // When: folder sync reconciles vanished UIDs
        let purged = uids_to_purge(&local, &server, true);

        // Then: local row (including body) is removed
        assert_eq!(purged, vec![50]);
    }

    #[tokio::test]
    async fn fetch_body_empty_drops_vanished_message() {
        // Given: local envelope without body for a UID absent on the server
        let path = std::env::temp_dir().join(format!(
            "imt-purge-test-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Db::open(&path).await.unwrap();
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
            unread_count: 1,
        };
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let msg_repo = MessageRepo::new(db.pool());
        let msg = Message {
            id: MessageId::new(),
            account_id: acc.id,
            folder_id: fld.id,
            thread_id: None,
            uid: Uid(18197),
            headers: MessageHeaders {
                rfc_message_id: Some("<a@b>".into()),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("a@b.com")],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "gone".into(),
                date: Utc::now(),
            },
            flags: vec![],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: "gone".into(),
            internal_date: Utc::now(),
        };
        msg_repo.upsert_envelope(&msg).await.unwrap();

        // When: fetch_body returns empty FETCH (server UID set empty) and purge applies
        let local = vec![UidBodyState {
            uid: 18197,
            has_body: false,
        }];
        let server = given_server(&[]);
        let purged = apply_uid_purge(&msg_repo, fld.id, &local, &server, true)
            .await
            .unwrap();

        // Then: local row is removed instead of only a protocol-error toast
        assert_eq!(purged, vec![18197]);
        assert!(msg_repo.get_by_uid(fld.id, Uid(18197)).await.is_err());

        let _ = std::fs::remove_file(&path);
    }
}
