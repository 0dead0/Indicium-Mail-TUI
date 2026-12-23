//! Message persistence (envelopes, bodies, flags).

use chrono::{DateTime, Utc};
use imt_core::{
    AccountId, Address, Attachment, Flag, FolderId, Message, MessageBody, MessageHeaders,
    MessageId, ThreadId, Uid,
};
use sqlx::Row;
use sqlx::SqlitePool;

use crate::repo::{uuid_bytes, uuid_from_slice};
use crate::{Result, StoreError};

/// Lightweight message table view for vanish reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UidBodyState {
    pub uid: u32,
    pub has_body: bool,
}

/// CRUD operations for messages.
pub struct MessageRepo<'a>(pub &'a SqlitePool);

impl<'a> MessageRepo<'a> {
    /// Wrap a pool reference.
    pub fn new(pool: &'a SqlitePool) -> Self {
        Self(pool)
    }

    /// Insert or replace the envelope of a message (no body).
    pub async fn upsert_envelope(&self, m: &Message) -> Result<()> {
        let id_bytes = uuid_bytes(&m.id.0);
        let acc_bytes = uuid_bytes(&m.account_id.0);
        let folder_bytes = uuid_bytes(&m.folder_id.0);
        let thread_bytes: Option<Vec<u8>> = m.thread_id.map(|t| uuid_bytes(&t.0));
        let refs_json = serde_json::to_string(&m.headers.references)?;
        let from_json = serde_json::to_string(&m.headers.from)?;
        let to_json = serde_json::to_string(&m.headers.to)?;
        let cc_json = serde_json::to_string(&m.headers.cc)?;
        let bcc_json = serde_json::to_string(&m.headers.bcc)?;
        let reply_to_json = serde_json::to_string(&m.headers.reply_to)?;
        let flags_json = serde_json::to_string(&m.flags)?;
        let has_body: i64 = if m.body.is_some() { 1 } else { 0 };
        let body_text: Option<String> = m.body.as_ref().and_then(|b| b.text_plain.clone());
        let body_html: Option<String> = m.body.as_ref().and_then(|b| b.text_html.clone());
        let attachments_json = serde_json::to_string(
            &m.body.as_ref().map(|b| b.attachments.clone()).unwrap_or_default(),
        )?;

        sqlx::query(
            "INSERT INTO messages (\
                id, account_id, folder_id, thread_id, uid, \
                rfc_message_id, in_reply_to, references_json, \
                from_json, to_json, cc_json, bcc_json, reply_to_json, \
                subject, date, internal_date, flags_json, size, snippet, \
                body_text, body_html, attachments_json, has_body, has_attachments) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24) \
             ON CONFLICT(folder_id, uid) DO UPDATE SET \
                id = excluded.id, \
                thread_id = excluded.thread_id, \
                rfc_message_id = excluded.rfc_message_id, \
                in_reply_to = excluded.in_reply_to, \
                references_json = excluded.references_json, \
                from_json = excluded.from_json, \
                to_json = excluded.to_json, \
                cc_json = excluded.cc_json, \
                bcc_json = excluded.bcc_json, \
                reply_to_json = excluded.reply_to_json, \
                subject = excluded.subject, \
                date = excluded.date, \
                internal_date = excluded.internal_date, \
                flags_json = excluded.flags_json, \
                size = excluded.size, \
                snippet = excluded.snippet, \
                has_attachments = max(messages.has_attachments, excluded.has_attachments)",
        )
        .bind(&id_bytes)
        .bind(&acc_bytes)
        .bind(&folder_bytes)
        .bind(thread_bytes.as_deref())
        .bind(m.uid.0 as i64)
        .bind(&m.headers.rfc_message_id)
        .bind(&m.headers.in_reply_to)
        .bind(&refs_json)
        .bind(&from_json)
        .bind(&to_json)
        .bind(&cc_json)
        .bind(&bcc_json)
        .bind(&reply_to_json)
        .bind(&m.headers.subject)
        .bind(m.headers.date)
        .bind(m.internal_date)
        .bind(&flags_json)
        .bind(m.size as i64)
        .bind(&m.snippet)
        .bind(&body_text)
        .bind(&body_html)
        .bind(&attachments_json)
        .bind(has_body)
        .bind(if m.has_attachments { 1_i64 } else { 0 })
        .execute(self.0)
        .await?;
        Ok(())
    }

    /// Persist the decoded body for a message.
    pub async fn set_body(&self, id: MessageId, body: &MessageBody) -> Result<()> {
        let id_bytes = uuid_bytes(&id.0);
        let attachments_json = serde_json::to_string(&body.attachments)?;
        // Now that the real parts are known, set the exact attachment flag.
        let has_attachments: i64 = if body.attachments.is_empty() { 0 } else { 1 };
        sqlx::query(
            "UPDATE messages SET body_text = ?1, body_html = ?2, attachments_json = ?3, has_body = 1, \
             has_attachments = ?4 WHERE id = ?5",
        )
        .bind(&body.text_plain)
        .bind(&body.text_html)
        .bind(&attachments_json)
        .bind(has_attachments)
        .bind(&id_bytes)
        .execute(self.0)
        .await?;
        Ok(())
    }

    /// Fetch a message by id (including body if stored).
    pub async fn get(&self, id: MessageId) -> Result<Message> {
        let id_bytes = uuid_bytes(&id.0);
        let row = sqlx::query(SELECT_MESSAGE)
            .bind(&id_bytes)
            .fetch_optional(self.0)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_message(&row)
    }

    /// Fetch a message by `(folder, uid)` pair.
    pub async fn get_by_uid(&self, folder_id: FolderId, uid: Uid) -> Result<Message> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let row = sqlx::query(SELECT_MESSAGE_BY_UID)
            .bind(&folder_bytes)
            .bind(uid.0 as i64)
            .fetch_optional(self.0)
            .await?
            .ok_or(StoreError::NotFound)?;
        row_to_message(&row)
    }

    /// Lowest stored UID in a folder, if any messages exist.
    pub async fn min_uid(&self, folder_id: FolderId) -> Result<Option<u32>> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let row = sqlx::query("SELECT MIN(uid) AS min_uid FROM messages WHERE folder_id = ?1")
            .bind(&folder_bytes)
            .fetch_one(self.0)
            .await?;
        let v: Option<i64> = row.try_get("min_uid")?;
        Ok(v.map(|u| u as u32))
    }

    /// UID + whether a body is stored, for every local message in a folder.
    pub async fn list_uid_states(&self, folder_id: FolderId) -> Result<Vec<UidBodyState>> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let rows = sqlx::query(
            "SELECT uid, has_body FROM messages WHERE folder_id = ?1 ORDER BY uid ASC",
        )
        .bind(&folder_bytes)
        .fetch_all(self.0)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let uid: i64 = row.try_get("uid")?;
            let has_body: i64 = row.try_get("has_body")?;
            out.push(UidBodyState {
                uid: uid as u32,
                has_body: has_body != 0,
            });
        }
        Ok(out)
    }

    /// One page of UID states, newest first, using the (folder_id, uid) index.
    pub async fn uid_state_page(
        &self,
        folder: FolderId,
        upper: u32,
        limit: u32,
    ) -> Result<Vec<UidBodyState>> {
        let rows: Vec<(u32, bool)> = sqlx::query_as(
            "SELECT uid, has_body FROM messages WHERE folder_id=? AND uid<=? ORDER BY uid DESC LIMIT ?",
        ).bind(uuid_bytes(&folder.0)).bind(upper).bind(limit).fetch_all(self.0).await?;
        Ok(rows
            .into_iter()
            .map(|(uid, has_body)| UidBodyState { uid, has_body })
            .collect())
    }

    /// List messages in a folder, newest first, paged.
    pub async fn list_by_folder(
        &self,
        folder_id: FolderId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Message>> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let rows = sqlx::query(LIST_BY_FOLDER)
            .bind(&folder_bytes)
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(self.0)
            .await?;
        rows.iter().map(row_to_message).collect()
    }

    /// List messages in a folder strictly older than `(before_date, before_uid)`,
    /// ordered newest first (`internal_date DESC, uid DESC`).
    pub async fn list_by_folder_before(
        &self,
        folder_id: FolderId,
        before_date: DateTime<Utc>,
        before_uid: Uid,
        limit: u32,
    ) -> Result<Vec<Message>> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let rows = sqlx::query(LIST_BY_FOLDER_BEFORE)
            .bind(&folder_bytes)
            .bind(before_date)
            .bind(before_uid.0 as i64)
            .bind(limit as i64)
            .fetch_all(self.0)
            .await?;
        rows.iter().map(row_to_message).collect()
    }

    /// Count total and unread messages stored locally for a folder without loading rows.
    pub async fn count_by_folder(&self, folder_id: FolderId) -> Result<(u32, u32)> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        let row = sqlx::query(
            "SELECT COUNT(*) AS total, \
             COALESCE(SUM(CASE WHEN NOT EXISTS ( \
                 SELECT 1 FROM json_each(flags_json) WHERE value = 'Seen' AND type = 'text' \
             ) THEN 1 ELSE 0 END), 0) AS unread \
             FROM messages WHERE folder_id = ?1",
        )
        .bind(&folder_bytes)
        .fetch_one(self.0)
        .await?;
        let total: i64 = row.try_get("total")?;
        let unread: i64 = row.try_get("unread")?;
        Ok((total as u32, unread as u32))
    }

    /// Replace the flag set for a message.
    pub async fn update_flags(&self, id: MessageId, flags: &[Flag]) -> Result<()> {
        let id_bytes = uuid_bytes(&id.0);
        let flags_json = serde_json::to_string(flags)?;
        sqlx::query("UPDATE messages SET flags_json = ?1 WHERE id = ?2")
            .bind(&flags_json)
            .bind(&id_bytes)
            .execute(self.0)
            .await?;
        Ok(())
    }

    /// Delete every message stored locally for a folder.
    pub async fn delete_by_folder(&self, folder_id: FolderId) -> Result<()> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        sqlx::query("DELETE FROM messages WHERE folder_id = ?1")
            .bind(&folder_bytes)
            .execute(self.0)
            .await?;
        Ok(())
    }

    /// Delete a message identified by `(folder, uid)`.
    pub async fn delete_by_uid(&self, folder_id: FolderId, uid: Uid) -> Result<()> {
        let folder_bytes = uuid_bytes(&folder_id.0);
        sqlx::query("DELETE FROM messages WHERE folder_id = ?1 AND uid = ?2")
            .bind(&folder_bytes)
            .bind(uid.0 as i64)
            .execute(self.0)
            .await?;
        Ok(())
    }
}

const COLUMNS: &str = "id, account_id, folder_id, thread_id, uid, \
    rfc_message_id, in_reply_to, references_json, \
    from_json, to_json, cc_json, bcc_json, reply_to_json, \
    subject, date, internal_date, flags_json, size, snippet, \
    body_text, body_html, attachments_json, has_body, has_attachments";

const SELECT_MESSAGE: &str =
    "SELECT id, account_id, folder_id, thread_id, uid, \
     rfc_message_id, in_reply_to, references_json, \
     from_json, to_json, cc_json, bcc_json, reply_to_json, \
     subject, date, internal_date, flags_json, size, snippet, \
     body_text, body_html, attachments_json, has_body, has_attachments \
     FROM messages WHERE id = ?1";

const SELECT_MESSAGE_BY_UID: &str =
    "SELECT id, account_id, folder_id, thread_id, uid, \
     rfc_message_id, in_reply_to, references_json, \
     from_json, to_json, cc_json, bcc_json, reply_to_json, \
     subject, date, internal_date, flags_json, size, snippet, \
     body_text, body_html, attachments_json, has_body, has_attachments \
     FROM messages WHERE folder_id = ?1 AND uid = ?2";

const LIST_BY_FOLDER: &str =
    "SELECT id, account_id, folder_id, thread_id, uid, \
     rfc_message_id, in_reply_to, references_json, \
     from_json, to_json, cc_json, bcc_json, reply_to_json, \
     subject, date, internal_date, flags_json, size, snippet, \
     body_text, body_html, attachments_json, has_body, has_attachments \
     FROM messages WHERE folder_id = ?1 \
     ORDER BY internal_date DESC, uid DESC LIMIT ?2 OFFSET ?3";

const LIST_BY_FOLDER_BEFORE: &str =
    "SELECT id, account_id, folder_id, thread_id, uid, \
     rfc_message_id, in_reply_to, references_json, \
     from_json, to_json, cc_json, bcc_json, reply_to_json, \
     subject, date, internal_date, flags_json, size, snippet, \
     body_text, body_html, attachments_json, has_body, has_attachments \
     FROM messages WHERE folder_id = ?1 \
     AND (internal_date < ?2 OR (internal_date = ?2 AND uid < ?3)) \
     ORDER BY internal_date DESC, uid DESC LIMIT ?4";

#[allow(dead_code)]
const _COLUMNS_REF: &str = COLUMNS;

pub(crate) const SEARCH_ENVELOPE_COLUMNS: &str = "m.id, m.account_id, m.folder_id, m.thread_id, m.uid, \
    m.rfc_message_id, m.in_reply_to, m.references_json, \
    m.from_json, m.to_json, m.cc_json, m.bcc_json, m.reply_to_json, \
    m.subject, m.date, m.internal_date, m.flags_json, m.size, m.snippet, \
    NULL AS body_text, NULL AS body_html, '[]' AS attachments_json, 0 AS has_body, m.has_attachments";

pub(crate) fn row_to_message(row: &sqlx::sqlite::SqliteRow) -> Result<Message> {
    let id_bytes: Vec<u8> = row.try_get("id")?;
    let acc_bytes: Vec<u8> = row.try_get("account_id")?;
    let folder_bytes: Vec<u8> = row.try_get("folder_id")?;
    let thread_bytes: Option<Vec<u8>> = row.try_get("thread_id")?;
    let uid: i64 = row.try_get("uid")?;
    let rfc_message_id: Option<String> = row.try_get("rfc_message_id")?;
    let in_reply_to: Option<String> = row.try_get("in_reply_to")?;
    let references_json: String = row.try_get("references_json")?;
    let from_json: String = row.try_get("from_json")?;
    let to_json: String = row.try_get("to_json")?;
    let cc_json: String = row.try_get("cc_json")?;
    let bcc_json: String = row.try_get("bcc_json")?;
    let reply_to_json: String = row.try_get("reply_to_json")?;
    let subject: String = row.try_get("subject")?;
    let date: DateTime<Utc> = row.try_get("date")?;
    let internal_date: DateTime<Utc> = row.try_get("internal_date")?;
    let flags_json: String = row.try_get("flags_json")?;
    let size: i64 = row.try_get("size")?;
    let snippet: String = row.try_get("snippet")?;
    let body_text: Option<String> = row.try_get("body_text")?;
    let body_html: Option<String> = row.try_get("body_html")?;
    let attachments_json: String = row.try_get("attachments_json")?;
    let has_body: i64 = row.try_get("has_body")?;
    let has_attachments: i64 = row.try_get("has_attachments").unwrap_or(0);

    let id_uuid = uuid_from_slice(&id_bytes).map_err(|e| StoreError::Other(e.to_string()))?;
    let acc_uuid = uuid_from_slice(&acc_bytes).map_err(|e| StoreError::Other(e.to_string()))?;
    let folder_uuid =
        uuid_from_slice(&folder_bytes).map_err(|e| StoreError::Other(e.to_string()))?;
    let thread_id = match thread_bytes {
        Some(b) => Some(ThreadId(
            uuid_from_slice(&b).map_err(|e| StoreError::Other(e.to_string()))?,
        )),
        None => None,
    };

    let references: Vec<String> = serde_json::from_str(&references_json)?;
    let from: Vec<Address> = serde_json::from_str(&from_json)?;
    let to: Vec<Address> = serde_json::from_str(&to_json)?;
    let cc: Vec<Address> = serde_json::from_str(&cc_json)?;
    let bcc: Vec<Address> = serde_json::from_str(&bcc_json)?;
    let reply_to: Vec<Address> = serde_json::from_str(&reply_to_json)?;
    let flags: Vec<Flag> = serde_json::from_str(&flags_json)?;
    let attachments: Vec<Attachment> = serde_json::from_str(&attachments_json)?;

    let body = if has_body != 0 {
        Some(MessageBody {
            text_plain: body_text,
            text_html: body_html,
            attachments,
        })
    } else {
        None
    };

    Ok(Message {
        id: MessageId(id_uuid),
        account_id: AccountId(acc_uuid),
        folder_id: FolderId(folder_uuid),
        thread_id,
        uid: Uid(uid as u32),
        headers: MessageHeaders {
            rfc_message_id,
            in_reply_to,
            references,
            from,
            to,
            cc,
            bcc,
            reply_to,
            subject,
            date,
        },
        flags,
        size: size as u64,
        body,
        has_attachments: has_attachments != 0,
        snippet,
        internal_date,
    })
}

#[cfg(test)]
mod has_attachments_tests {
    use super::*;
    use crate::{AccountRepo, Db, FolderRepo};
    use chrono::Utc;
    use imt_core::{
        Account, AccountId, Address, Attachment, AuthMethod, Flag, Folder, FolderId, FolderRole,
        ImapConfig, Message, MessageBody, MessageHeaders, MessageId, SmtpConfig, Tls, Uid,
    };

    fn tmp_db_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("imt-store-test-{}.sqlite3", uuid::Uuid::new_v4().simple()))
    }

    fn account() -> Account {
        let auth = AuthMethod::Password { username: "me@example.com".into() };
        Account {
            id: AccountId::new(),
            display_name: "Me".into(),
            address: Address::named("Me", "me@example.com"),
            imap: ImapConfig { host: "imap".into(), port: 993, tls: Tls::Implicit, auth: auth.clone() },
            smtp: SmtpConfig { host: "smtp".into(), port: 465, tls: Tls::Implicit, auth },
            order: 0,
            keep_on_server: true,
        }
    }

    fn folder(account_id: AccountId) -> Folder {
        Folder {
            id: FolderId::new(), account_id, path: "Sent".into(), name: "Sent".into(),
            role: FolderRole::Sent, uid_validity: 1, uid_next: 2, message_count: 0, unread_count: 0,
        }
    }

    fn envelope(account_id: AccountId, folder_id: FolderId, uid: u32, has_attachments: bool) -> Message {
        Message {
            id: MessageId::new(), account_id, folder_id, thread_id: None, uid: Uid(uid),
            headers: MessageHeaders {
                rfc_message_id: Some(format!("<{uid}@x>")), in_reply_to: None, references: vec![],
                from: vec![Address::new("a@b.com")], to: vec![], cc: vec![], bcc: vec![], reply_to: vec![],
                subject: "s".into(), date: Utc::now(),
            },
            flags: vec![Flag::Seen], size: 10, body: None, has_attachments, snippet: "s".into(),
            internal_date: Utc::now(),
        }
    }

    #[tokio::test]
    async fn flag_persists_and_is_corrected_by_body() {
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();

        let mrepo = MessageRepo::new(db.pool());

        // Envelope says it has attachments (header heuristic). Persists.
        let m1 = envelope(acc.id, fld.id, 1, true);
        mrepo.upsert_envelope(&m1).await.unwrap();
        let got = mrepo.get_by_uid(fld.id, Uid(1)).await.unwrap();
        assert!(got.has_attachments, "envelope flag should persist");
        assert!(got.body.is_none());

        // Body turns out to have NO real attachments -> flag corrected to false.
        mrepo.set_body(m1.id, &MessageBody { text_plain: Some("hi".into()), text_html: None, attachments: vec![] }).await.unwrap();
        let got = mrepo.get(m1.id).await.unwrap();
        assert!(!got.has_attachments, "body with no parts clears the flag");

        // Envelope says no attachments, but body has one -> flag set true.
        let m2 = envelope(acc.id, fld.id, 2, false);
        mrepo.upsert_envelope(&m2).await.unwrap();
        let att = Attachment { filename: "a.pdf".into(), mime_type: "application/pdf".into(), size: 3, part_id: "2".into(), content_id: None, inline: false, temp_path: None };
        mrepo.set_body(m2.id, &MessageBody { text_plain: Some("hi".into()), text_html: None, attachments: vec![att] }).await.unwrap();
        let got = mrepo.get(m2.id).await.unwrap();
        assert!(got.has_attachments, "body with a part sets the flag");
        assert_eq!(got.body.unwrap().attachments.len(), 1);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn list_uid_states_reports_uid_and_has_body() {
        // Given: two local envelopes, one with a downloaded body
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());
        let m1 = envelope(acc.id, fld.id, 18197, false);
        let m2 = envelope(acc.id, fld.id, 50, false);
        mrepo.upsert_envelope(&m1).await.unwrap();
        mrepo.upsert_envelope(&m2).await.unwrap();
        mrepo
            .set_body(
                m2.id,
                &MessageBody {
                    text_plain: Some("archived".into()),
                    text_html: None,
                    attachments: vec![],
                },
            )
            .await
            .unwrap();

        // When: listing UID states for the folder
        let states = mrepo.list_uid_states(fld.id).await.unwrap();

        // Then: both UIDs appear with correct has_body
        let mut pairs: Vec<(u32, bool)> = states.into_iter().map(|s| (s.uid, s.has_body)).collect();
        pairs.sort_by_key(|(u, _)| *u);
        assert_eq!(pairs, vec![(50, true), (18197, false)]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn count_by_folder_counts_total_and_unread_ignoring_custom_flags() {
        // Given: a folder with 1 seen message, 1 unread message, and 1 unread message with Custom("Seen")
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let mut seen = envelope(acc.id, fld.id, 1, false);
        seen.flags = vec![Flag::Seen];
        let mut unread = envelope(acc.id, fld.id, 2, false);
        unread.flags.clear();
        let mut custom_seen = envelope(acc.id, fld.id, 3, false);
        custom_seen.flags = vec![Flag::Custom("Seen".into())];
        mrepo.upsert_envelope(&seen).await.unwrap();
        mrepo.upsert_envelope(&unread).await.unwrap();
        mrepo.upsert_envelope(&custom_seen).await.unwrap();

        // When: counting total and unread messages via SQL
        let (total, unread_count) = mrepo.count_by_folder(fld.id).await.unwrap();

        // Then: total is 3 and unread is 2 (Custom("Seen") is not Flag::Seen)
        assert_eq!((total, unread_count), (3, 2));

        let _ = std::fs::remove_file(&path);
    }
}
