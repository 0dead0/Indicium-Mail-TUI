//! Shared SQLite/model test fixtures for `imt` unit and e2e tests.

use std::path::PathBuf;
use std::sync::Arc;

use imt_core::{
    Account, AccountId, Address, AuthMethod, Folder, FolderId, FolderRole, ImapConfig, Message,
    MessageHeaders, MessageId, SmtpConfig, Tls, Uid,
};
use imt_store::Db;

pub(crate) fn tmp_db_path(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{prefix}-{}.sqlite3", uuid::Uuid::new_v4().simple()))
}

pub(crate) async fn temp_db(prefix: &str) -> (PathBuf, Arc<Db>) {
    let path = tmp_db_path(prefix);
    let db = Arc::new(Db::open(&path).await.unwrap());
    (path, db)
}

pub(crate) fn sample_account() -> Account {
    let auth = AuthMethod::Password {
        username: "me@example.com".into(),
    };
    Account {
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
    }
}

pub(crate) fn sample_folder(
    account_id: AccountId,
    path: &str,
    role: FolderRole,
    uid_next: u32,
    message_count: u32,
    unread_count: u32,
) -> Folder {
    Folder {
        id: FolderId::new(),
        account_id,
        path: path.into(),
        name: path.into(),
        role,
        uid_validity: 1,
        uid_next,
        message_count,
        unread_count,
    }
}

pub(crate) fn sample_message(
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
        uid: Uid(uid),
        headers: MessageHeaders {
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
