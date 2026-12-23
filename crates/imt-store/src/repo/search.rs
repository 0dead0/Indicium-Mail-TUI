//! FTS5-backed message search with optional `after:` / `before:` date filters.

use imt_core::{is_empty_search, parse_search_query, AccountId, FolderId, Message, MessageId};
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqlitePool;

use crate::repo::messages::{row_to_message, SEARCH_ENVELOPE_COLUMNS};
use crate::repo::{uuid_bytes, uuid_from_slice};
use crate::{Result, StoreError};

/// Read-only search queries.
pub struct SearchRepo<'a>(pub &'a SqlitePool);

impl<'a> SearchRepo<'a> {
    /// Wrap a pool reference.
    pub fn new(pool: &'a SqlitePool) -> Self {
        Self(pool)
    }

    /// Run a search query, optionally constrained to a single account.
    ///
    /// Supports `after:` / `before:` tokens (local calendar day, Gmail-like bounds).
    /// Remaining tokens are FTS5 full-text. Date-only queries skip FTS.
    pub async fn query(
        &self,
        account_id: Option<AccountId>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<MessageId>> {
        let parsed = parse_search_query(query);
        // Effective-empty ("" or only ignored bad tokens) → no rows (do not dump recent mail).
        // Date-only queries still run below (bounds set ⇒ not empty).
        if is_empty_search(&parsed) {
            return Ok(Vec::new());
        }

        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT m.id AS id FROM messages m ");
        push_search_clauses(&mut qb, &parsed, account_id, None, limit, false);

        let rows = qb.build().fetch_all(self.0).await?;
        ids_from_rows(rows)
    }

    /// Return a page of TUI envelopes using token prefixes,
    /// optionally constrained to an account and/or folder.
    pub async fn query_messages(
        &self,
        account_id: Option<AccountId>,
        folder_id: Option<FolderId>,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Message>> {
        let parsed = parse_search_query(query);
        if is_empty_search(&parsed) {
            return Ok(Vec::new());
        }

        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT ");
        qb.push(SEARCH_ENVELOPE_COLUMNS);
        qb.push(" FROM messages m ");
        push_search_clauses(&mut qb, &parsed, account_id, folder_id, limit, true);
        qb.push(" OFFSET ").push_bind(i64::from(offset));

        let rows = qb.build().fetch_all(self.0).await?;
        rows.iter().map(row_to_message).collect()
    }
}

fn push_search_clauses(
    qb: &mut QueryBuilder<Sqlite>,
    parsed: &imt_core::ParsedSearchQuery,
    account_id: Option<AccountId>,
    folder_id: Option<FolderId>,
    limit: u32,
    prefix: bool,
) {
    if parsed.text.is_empty() {
        qb.push("WHERE 1=1");
    } else {
        let escaped = escape_fts_query(&parsed.text, prefix);
        qb.push("JOIN messages_fts f ON f.rowid = m.rowid WHERE messages_fts MATCH ");
        qb.push_bind(escaped);
    }

    if let Some(acc) = account_id {
        qb.push(" AND m.account_id = ");
        qb.push_bind(uuid_bytes(&acc.0));
    }
    if let Some(folder) = folder_id {
        qb.push(" AND m.folder_id = ");
        qb.push_bind(uuid_bytes(&folder.0));
    }
    if let Some(after) = parsed.after {
        qb.push(" AND m.internal_date >= ");
        qb.push_bind(after);
    }
    if let Some(before) = parsed.before {
        qb.push(" AND m.internal_date < ");
        qb.push_bind(before);
    }

    qb.push(" ORDER BY m.internal_date DESC, m.uid DESC, m.id DESC LIMIT ");
    qb.push_bind(limit as i64);
}

fn ids_from_rows(rows: Vec<sqlx::sqlite::SqliteRow>) -> Result<Vec<MessageId>> {
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let bytes: Vec<u8> = row.try_get("id")?;
        let id = uuid_from_slice(&bytes).map_err(|e| StoreError::Other(e.to_string()))?;
        ids.push(MessageId(id));
    }
    Ok(ids)
}

/// Quote each whitespace-split token to defang FTS5 syntax in user input.
fn escape_fts_query(input: &str, prefix: bool) -> String {
    let mut parts = Vec::new();
    let suffix = if prefix { "*" } else { "" };
    for tok in input.split_whitespace() {
        let cleaned: String = tok.replace('"', "");
        if cleaned.is_empty() {
            continue;
        }
        parts.push(format!("\"{cleaned}\"{suffix}"));
    }
    if parts.is_empty() {
        "\"\"".to_string()
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
mod after_date_tests {
    use super::*;
    use crate::{AccountRepo, Db, FolderRepo, MessageRepo};
    use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
    use imt_core::{
        Account, AccountId, Address, AuthMethod, Flag, Folder, FolderId, FolderRole, ImapConfig,
        Message, MessageHeaders, MessageId, SmtpConfig, Tls, Uid,
    };

    fn tmp_db_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("imt-search-test-{}.sqlite3", uuid::Uuid::new_v4().simple()))
    }

    fn account() -> Account {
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

    fn folder(account_id: AccountId) -> Folder {
        Folder {
            id: FolderId::new(),
            account_id,
            path: "INBOX".into(),
            name: "Inbox".into(),
            role: FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 2,
            message_count: 0,
            unread_count: 0,
        }
    }

    fn envelope(
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        internal_date: DateTime<Utc>,
    ) -> Message {
        Message {
            id: MessageId::new(),
            account_id,
            folder_id,
            thread_id: None,
            uid: Uid(uid),
            headers: MessageHeaders {
                rfc_message_id: Some(format!("<{uid}@x>")),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("a@b.com")],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "s".into(),
                date: internal_date,
            },
            flags: vec![Flag::Seen],
            size: 10,
            body: None,
            has_attachments: false,
            snippet: "s".into(),
            internal_date,
        }
    }

    fn local_midnight(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        let naive = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        Local
            .from_local_datetime(&naive)
            .single()
            .expect("unambiguous local midnight")
            .with_timezone(&Utc)
    }

    #[tokio::test]
    async fn after_includes_start_of_local_day() {
        // Given: cached messages just before and on/after a local calendar day's start
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let day_start = local_midnight(2024, 6, 15);
        let before = envelope(acc.id, fld.id, 1, day_start - chrono::Duration::seconds(1));
        let on_or_after = envelope(acc.id, fld.id, 2, day_start);
        mrepo.upsert_envelope(&before).await.unwrap();
        mrepo.upsert_envelope(&on_or_after).await.unwrap();

        // When: search is after:YYYY-MM-DD for that day
        let ids = SearchRepo::new(db.pool())
            .query(None, "after:2024-06-15", 50)
            .await
            .unwrap();

        // Then: only messages with internal_date >= that local midnight are returned
        assert_eq!(ids, vec![on_or_after.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn before_excludes_that_local_day() {
        // Given: cached messages on a local day and earlier
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let day_start = local_midnight(2024, 6, 15);
        let earlier = envelope(acc.id, fld.id, 1, day_start - chrono::Duration::seconds(1));
        let on_day = envelope(acc.id, fld.id, 2, day_start);
        mrepo.upsert_envelope(&earlier).await.unwrap();
        mrepo.upsert_envelope(&on_day).await.unwrap();

        // When: search is before:YYYY-MM-DD for that day
        let ids = SearchRepo::new(db.pool())
            .query(None, "before:2024-06-15", 50)
            .await
            .unwrap();

        // Then: only messages with internal_date < that local midnight are returned
        assert_eq!(ids, vec![earlier.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn after_and_before_intersect() {
        // Given: cached messages inside and outside a local date window
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let start = local_midnight(2024, 6, 10);
        let end = local_midnight(2024, 6, 20);
        let too_early = envelope(acc.id, fld.id, 1, start - chrono::Duration::hours(1));
        let inside = envelope(acc.id, fld.id, 2, start + chrono::Duration::days(1));
        let too_late = envelope(acc.id, fld.id, 3, end);
        mrepo.upsert_envelope(&too_early).await.unwrap();
        mrepo.upsert_envelope(&inside).await.unwrap();
        mrepo.upsert_envelope(&too_late).await.unwrap();

        // When: search is after:START before:END
        let ids = SearchRepo::new(db.pool())
            .query(None, "after:2024-06-10 before:2024-06-20", 50)
            .await
            .unwrap();

        // Then: only messages in [START local midnight, END local midnight) are returned
        assert_eq!(ids, vec![inside.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn text_plus_after_applies_both() {
        // Given: cached messages some matching FTS "invoice", some not, across dates
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let day_start = local_midnight(2024, 6, 15);
        let mut old_hit = envelope(acc.id, fld.id, 1, day_start - chrono::Duration::days(5));
        old_hit.headers.subject = "invoice old".into();
        old_hit.snippet = "invoice old".into();
        let mut new_hit = envelope(acc.id, fld.id, 2, day_start);
        new_hit.headers.subject = "invoice new".into();
        new_hit.snippet = "invoice new".into();
        let mut new_miss = envelope(acc.id, fld.id, 3, day_start);
        new_miss.headers.subject = "receipt".into();
        new_miss.snippet = "receipt".into();
        mrepo.upsert_envelope(&old_hit).await.unwrap();
        mrepo.upsert_envelope(&new_hit).await.unwrap();
        mrepo.upsert_envelope(&new_miss).await.unwrap();

        // When: search is invoice after:YYYY-MM-DD
        let ids = SearchRepo::new(db.pool())
            .query(None, "invoice after:2024-06-15", 50)
            .await
            .unwrap();

        // Then: only FTS hits that also satisfy the after bound are returned
        assert_eq!(ids, vec![new_hit.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn plain_text_search_unchanged() {
        // Given: cached messages searchable by subject/body today
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let mut hit = envelope(acc.id, fld.id, 1, Utc::now());
        hit.headers.subject = "unique-widget".into();
        hit.snippet = "unique-widget".into();
        let mut miss = envelope(acc.id, fld.id, 2, Utc::now());
        miss.headers.subject = "other".into();
        miss.snippet = "other".into();
        mrepo.upsert_envelope(&hit).await.unwrap();
        mrepo.upsert_envelope(&miss).await.unwrap();

        // When: search has no after:/before: tokens
        let ids = SearchRepo::new(db.pool())
            .query(None, "unique-widget", 50)
            .await
            .unwrap();

        // Then: results match current FTS behavior
        assert_eq!(ids, vec![hit.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn bad_after_token_ignored() {
        // Given: cached messages and a query with after:nope plus other terms
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let mut hit = envelope(acc.id, fld.id, 1, Utc::now());
        hit.headers.subject = "alpha".into();
        hit.snippet = "alpha".into();
        mrepo.upsert_envelope(&hit).await.unwrap();

        // When: search runs
        let ids = SearchRepo::new(db.pool())
            .query(None, "alpha after:nope", 50)
            .await
            .unwrap();

        // Then: after:nope is ignored and the remaining query still runs
        assert_eq!(ids, vec![hit.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn bad_after_token_alone_returns_no_rows() {
        // Given: cached messages and a query that is only an ignored date token
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let mut hit = envelope(acc.id, fld.id, 1, Utc::now());
        hit.headers.subject = "alone".into();
        hit.snippet = "alone".into();
        mrepo.upsert_envelope(&hit).await.unwrap();

        // When: search is after:nope
        let ids = SearchRepo::new(db.pool())
            .query(None, "after:nope", 50)
            .await
            .unwrap();

        // Then: effective-empty store/MCP search returns no rows (not an unfiltered dump)
        assert!(ids.is_empty());
        assert!(
            MessageRepo::new(db.pool()).get(hit.id).await.is_ok(),
            "message still in store"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn spaced_after_applies_date_bound() {
        // Given: messages straddling a local day
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let day_start = local_midnight(2024, 6, 15);
        let before = envelope(acc.id, fld.id, 1, day_start - chrono::Duration::seconds(1));
        let on_or_after = envelope(acc.id, fld.id, 2, day_start);
        mrepo.upsert_envelope(&before).await.unwrap();
        mrepo.upsert_envelope(&on_or_after).await.unwrap();

        // When: search is after: YYYY-MM-DD (space after colon)
        let ids = SearchRepo::new(db.pool())
            .query(None, "after: 2024-06-15", 50)
            .await
            .unwrap();

        // Then: same as after:2024-06-15
        assert_eq!(ids, vec![on_or_after.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn duplicate_after_last_wins() {
        // Given: cached messages and a query with two after: values
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let early = local_midnight(2024, 1, 1);
        let late = local_midnight(2024, 6, 1);
        let old = envelope(acc.id, fld.id, 1, early);
        let new = envelope(acc.id, fld.id, 2, late);
        mrepo.upsert_envelope(&old).await.unwrap();
        mrepo.upsert_envelope(&new).await.unwrap();

        // When: search runs (last after: is June)
        let ids = SearchRepo::new(db.pool())
            .query(None, "after:2024-01-01 after:2024-06-01", 50)
            .await
            .unwrap();

        // Then: only the last after: bound is applied
        assert_eq!(ids, vec![new.id]);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn relative_after_uses_local_day_rules() {
        // Given: cached messages around "today" in local time
        let path = tmp_db_path();
        let db = Db::open(&path).await.unwrap();
        let acc = account();
        let fld = folder(acc.id);
        AccountRepo::new(db.pool()).upsert(&acc).await.unwrap();
        FolderRepo::new(db.pool()).upsert(&fld).await.unwrap();
        let mrepo = MessageRepo::new(db.pool());

        let today = chrono::Local::now().date_naive();
        let today_start = local_midnight(today.year(), today.month(), today.day());
        let eight_days_ago = today_start - chrono::Duration::days(8);
        let three_days_ago = today_start - chrono::Duration::days(3);
        let old = envelope(acc.id, fld.id, 1, eight_days_ago);
        let recent = envelope(acc.id, fld.id, 2, three_days_ago);
        mrepo.upsert_envelope(&old).await.unwrap();
        mrepo.upsert_envelope(&recent).await.unwrap();

        // When: search uses after:7d
        let ids = SearchRepo::new(db.pool())
            .query(None, "after:7d", 50)
            .await
            .unwrap();

        // Then: the same local-day >= rules apply as for absolute dates
        assert_eq!(ids, vec![recent.id]);

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod scoped_message_search_tests {
    use super::*;
    use crate::{AccountRepo, Db, FolderRepo, MessageRepo};
    use chrono::{DateTime, Utc};
    use imt_core::{
        Account, AccountId, Address, AuthMethod, Folder, FolderId, FolderRole, ImapConfig,
        Message, MessageBody, MessageHeaders, MessageId, SmtpConfig, Tls, Uid,
    };

    struct ScopedSearchFixture {
        path: std::path::PathBuf,
        db: Db,
        acc1: AccountId,
        acc1_inbox: FolderId,
        acc2: AccountId,
        msg_acc1_inbox: MessageId,
        msg_acc1_sent: MessageId,
        msg_acc2_inbox: MessageId,
    }

    impl Drop for ScopedSearchFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn make_account(email: &str) -> Account {
        let auth = AuthMethod::Password {
            username: email.into(),
        };
        Account {
            id: AccountId::new(),
            display_name: email.into(),
            address: Address::named(email, email),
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

    fn make_folder(account_id: AccountId, name: &str, role: FolderRole) -> Folder {
        Folder {
            id: FolderId::new(),
            account_id,
            path: name.into(),
            name: name.into(),
            role,
            uid_validity: 1,
            uid_next: 100,
            message_count: 1,
            unread_count: 0,
        }
    }

    fn make_message(
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        subject: &str,
        internal_date: DateTime<Utc>,
    ) -> Message {
        Message {
            id: MessageId::new(),
            account_id,
            folder_id,
            thread_id: None,
            uid: Uid(uid),
            headers: MessageHeaders {
                rfc_message_id: Some(format!("<{uid}@example.com>")),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("shop@playsklep.example")],
                to: vec![Address::new("me@example.com")],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: subject.into(),
                date: internal_date,
            },
            flags: vec![],
            size: 100,
            snippet: subject.into(),
            body: None,
            has_attachments: false,
            internal_date,
        }
    }

    async fn given_two_accounts_with_matching_messages() -> ScopedSearchFixture {
        let path = std::env::temp_dir().join(format!(
            "imt-scoped-search-{}.sqlite3",
            uuid::Uuid::new_v4().simple()
        ));
        let db = Db::open(&path).await.unwrap();
        let acc1 = make_account("one@example.com");
        let acc2 = make_account("two@example.com");
        AccountRepo::new(db.pool()).upsert(&acc1).await.unwrap();
        AccountRepo::new(db.pool()).upsert(&acc2).await.unwrap();

        let acc1_inbox = make_folder(acc1.id, "INBOX", FolderRole::Inbox);
        let acc1_sent = make_folder(acc1.id, "Sent", FolderRole::Sent);
        let acc2_inbox = make_folder(acc2.id, "INBOX", FolderRole::Inbox);
        let frepo = FolderRepo::new(db.pool());
        frepo.upsert(&acc1_inbox).await.unwrap();
        frepo.upsert(&acc1_sent).await.unwrap();
        frepo.upsert(&acc2_inbox).await.unwrap();

        let mrepo = MessageRepo::new(db.pool());
        let t1 = DateTime::from_timestamp(1_700_000_100, 0).unwrap();
        let t2 = DateTime::from_timestamp(1_700_000_200, 0).unwrap();
        let t3 = DateTime::from_timestamp(1_700_000_300, 0).unwrap();

        let m_acc1_inbox = make_message(acc1.id, acc1_inbox.id, 1, "Order from playsklep", t1);
        let m_acc1_sent = make_message(acc1.id, acc1_sent.id, 2, "Re: playsklep receipt", t2);
        let m_acc2_inbox = make_message(acc2.id, acc2_inbox.id, 3, "Other account playsklep", t3);

        mrepo.upsert_envelope(&m_acc1_inbox).await.unwrap();
        mrepo
            .set_body(
                m_acc1_inbox.id,
                &MessageBody {
                    text_plain: Some("Full playsklep order body".into()),
                    text_html: None,
                    attachments: vec![],
                },
            )
            .await
            .unwrap();
        mrepo.upsert_envelope(&m_acc1_sent).await.unwrap();
        mrepo.upsert_envelope(&m_acc2_inbox).await.unwrap();

        ScopedSearchFixture {
            path,
            db,
            acc1: acc1.id,
            acc1_inbox: acc1_inbox.id,
            acc2: acc2.id,
            msg_acc1_inbox: m_acc1_inbox.id,
            msg_acc1_sent: m_acc1_sent.id,
            msg_acc2_inbox: m_acc2_inbox.id,
        }
    }

    async fn when_searching_messages(
        db: &Db,
        account_id: Option<AccountId>,
        folder_id: Option<FolderId>,
        query: &str,
    ) -> Vec<Message> {
        SearchRepo::new(db.pool())
            .query_messages(account_id, folder_id, query, 50, 0)
            .await
            .unwrap()
    }

    fn then_returned_ids_are(results: &[Message], expected: &[MessageId]) {
        let actual: Vec<MessageId> = results.iter().map(|m| m.id).collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn folder_scoped_query_returns_only_matching_envelopes() {
        // Tests that SearchRepo::query_messages filters by folder_id without loading stored bodies.
        // Given: two accounts with matching messages across INBOX and Sent
        let fx = given_two_accounts_with_matching_messages().await;

        // When: searching within acc1 INBOX
        let results =
            when_searching_messages(&fx.db, Some(fx.acc1), Some(fx.acc1_inbox), "playsklep").await;

        // Then: only the acc1 INBOX message is returned, without its stored body
        then_returned_ids_are(&results, &[fx.msg_acc1_inbox]);
        assert!(results[0].body.is_none());
    }

    #[tokio::test]
    async fn account_scoped_query_returns_all_folders_newest_first() {
        // Tests that SearchRepo::query_messages with account_id only returns all matching folders for that account newest-first.
        // Given: two accounts with matching messages across INBOX and Sent
        let fx = given_two_accounts_with_matching_messages().await;

        // When: searching across all folders of acc1
        let results = when_searching_messages(&fx.db, Some(fx.acc1), None, "playsklep").await;

        // Then: both acc1 messages are returned newest-first, excluding acc2
        then_returned_ids_are(&results, &[fx.msg_acc1_sent, fx.msg_acc1_inbox]);
        assert_ne!(fx.acc1, fx.acc2);
    }

    #[tokio::test]
    async fn global_query_returns_matches_across_all_accounts() {
        // Tests that SearchRepo::query_messages with no account/folder scope returns all matches newest-first.
        // Given: two accounts with matching messages across INBOX and Sent
        let fx = given_two_accounts_with_matching_messages().await;

        // When: searching with no account or folder constraint
        let results = when_searching_messages(&fx.db, None, None, "playsklep").await;

        // Then: all three messages are returned newest-first
        then_returned_ids_are(
            &results,
            &[fx.msg_acc2_inbox, fx.msg_acc1_sent, fx.msg_acc1_inbox],
        );
    }

    #[tokio::test]
    async fn prefix_query_matches_partial_word_in_fts5() {
        // Tests that incremental typing (prefix like "play") matches full tokens ("playsklep") via FTS5.
        // Given: two accounts with matching messages containing "playsklep"
        let fx = given_two_accounts_with_matching_messages().await;

        // When: searching by a word prefix within acc1 INBOX
        let results =
            when_searching_messages(&fx.db, Some(fx.acc1), Some(fx.acc1_inbox), "play").await;

        // Then: the message containing "playsklep" is returned
        then_returned_ids_are(&results, &[fx.msg_acc1_inbox]);
    }

    #[tokio::test]
    async fn mcp_search_requires_whole_tokens() {
        // Given messages containing only the longer token "playsklep".
        let fx = given_two_accounts_with_matching_messages().await;
        // When MCP searches for a prefix.
        let ids = SearchRepo::new(fx.db.pool()).query(None, "play", 50).await.unwrap();
        // Then incremental TUI matching does not affect MCP.
        assert!(ids.is_empty());
    }
}
