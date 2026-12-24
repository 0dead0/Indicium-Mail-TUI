//! IMAP backend implementation built on `async-imap` and `async-native-tls`.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::imap_proto::{BodyStructure, MailboxDatum, Response as ImapResponse};
use async_imap::Authenticator;
use async_imap::extensions::idle::{Handle as ImapIdleHandle, IdleResponse};
use async_imap::types::{Fetch, Flag as ImapFlag, Name, NameAttribute};
use async_imap::{Client, Session};
use async_native_tls::TlsStream;
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use futures::TryStreamExt;
use mail_parser::{Address as MpAddress, HeaderValue, MessageParser, MimeHeaders, PartType};
use tokio::io::{AsyncRead as TokioAsyncRead, AsyncWrite as TokioAsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{interval, timeout};

use crate::oauth::xoauth2_sasl;

use imt_core::{
    Account, Address, Attachment, AuthMethod, Flag, FolderRole, MessageBody, MessageHeaders, Tls,
};

use crate::backend::{
    EnvelopeFetch, FolderInfo, FolderState, IdleEvent, IdleHandle, IdleHandleImpl, MailBackend,
    UidRange,
};
use crate::error::{NetError, Result};

/// Provides the password for a given username on demand.
pub type PasswordProvider = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// IMAP transport stream, either implicitly TLS-wrapped or plain TCP.
enum ImapStream {
    Tls(TlsStream<TcpStream>),
    Plain(TcpStream),
}

impl TokioAsyncRead for ImapStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
            ImapStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl TokioAsyncWrite for ImapStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
            ImapStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(s).poll_flush(cx),
            ImapStream::Plain(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
            ImapStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

impl std::fmt::Debug for ImapStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ImapStream")
    }
}

type ImapSession = Session<ImapStream>;

/// IMAP backend tied to a single account.
pub struct ImapBackend {
    account: Account,
    password_provider: PasswordProvider,
    session: Arc<Mutex<SessionSlot>>,
    has_idle: Arc<Mutex<Option<bool>>>,
    has_move: Arc<Mutex<Option<bool>>>,
    has_uidplus: Arc<Mutex<Option<bool>>>,
}

/// Holds either an owned session, an active IDLE handle, or nothing.
enum SessionSlot {
    /// Not connected.
    Empty,
    /// Owned session ready for commands.
    Owned(Box<ImapSession>),
    /// Session has been moved into an IDLE handle elsewhere.
    InIdle,
}

impl SessionSlot {
    fn take_owned(&mut self) -> Result<Box<ImapSession>> {
        match std::mem::replace(self, SessionSlot::Empty) {
            SessionSlot::Owned(s) => Ok(s),
            SessionSlot::Empty => {
                *self = SessionSlot::Empty;
                Err(NetError::other("not connected"))
            }
            SessionSlot::InIdle => {
                *self = SessionSlot::InIdle;
                Err(NetError::other("session is busy in IDLE"))
            }
        }
    }

    fn as_mut_owned(&mut self) -> Result<&mut ImapSession> {
        match self {
            SessionSlot::Owned(s) => Ok(s.as_mut()),
            SessionSlot::Empty => Err(NetError::other("not connected")),
            SessionSlot::InIdle => Err(NetError::other("session is busy in IDLE")),
        }
    }
}

/// Pluggable XOAUTH2 SASL authenticator. Yields the raw (un-base64-encoded)
/// IR bytes; async-imap base64-encodes them on the wire.
struct XOAuth2Authenticator {
    raw: Vec<u8>,
    used: bool,
}

impl Authenticator for &mut XOAuth2Authenticator {
    type Response = Vec<u8>;
    fn process(&mut self, _challenge: &[u8]) -> <Self as Authenticator>::Response {
        if !self.used {
            self.used = true;
            self.raw.clone()
        } else {
            // Server sent a follow-up challenge containing an error JSON; respond empty to abort.
            Vec::new()
        }
    }
}

impl ImapBackend {
    /// Construct a new backend; no network activity happens until `connect`.
    pub fn new(account: Account, password_provider: PasswordProvider) -> Self {
        Self {
            account,
            password_provider,
            session: Arc::new(Mutex::new(SessionSlot::Empty)),
            has_idle: Arc::new(Mutex::new(None)),
            has_move: Arc::new(Mutex::new(None)),
            has_uidplus: Arc::new(Mutex::new(None)),
        }
    }

    async fn open_session(&self) -> Result<ImapSession> {
        let host = self.account.imap.host.clone();
        let port = self.account.imap.port;
        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| NetError::Connect(format!("tcp connect {}:{}: {}", host, port, e)))?;

        let stream = match self.account.imap.tls {
            Tls::Implicit => {
                let tls = async_native_tls::connect(host.as_str(), tcp)
                    .await
                    .map_err(|e| NetError::Tls(e.to_string()))?;
                ImapStream::Tls(tls)
            }
            Tls::None => ImapStream::Plain(tcp),
            Tls::StartTls => {
                let plain = ImapStream::Plain(tcp);
                let mut client = Client::new(plain);
                let _ = client
                    .read_response()
                    .await
                    .ok_or_else(|| NetError::Protocol("missing greeting".into()))?
                    .map_err(|e| NetError::Protocol(e.to_string()))?;
                client
                    .run_command_and_check_ok("STARTTLS", None)
                    .await
                    .map_err(|e| NetError::Protocol(format!("STARTTLS: {}", e)))?;
                let inner = client.into_inner();
                let raw_tcp = match inner {
                    ImapStream::Plain(t) => t,
                    ImapStream::Tls(_) => unreachable!("starttls began on plain stream"),
                };
                let tls = async_native_tls::connect(host.as_str(), raw_tcp)
                    .await
                    .map_err(|e| NetError::Tls(e.to_string()))?;
                let stream = ImapStream::Tls(tls);
                let client = Client::new(stream);
                return self.authenticate(&mut Some(client)).await;
            }
        };

        let mut client = Client::new(stream);
        let _ = client
            .read_response()
            .await
            .ok_or_else(|| NetError::Protocol("missing greeting".into()))?
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let mut slot = Some(client);
        self.authenticate(&mut slot).await
    }

    async fn authenticate(&self, slot: &mut Option<Client<ImapStream>>) -> Result<ImapSession> {
        let client = slot.take().ok_or_else(|| NetError::other("no client"))?;
        match &self.account.imap.auth {
            AuthMethod::Password { username } => {
                let password = (self.password_provider)(username).ok_or_else(|| {
                    NetError::Auth(format!("no password available for {}", username))
                })?;
                client
                    .login(username, password)
                    .await
                    .map_err(|(e, _)| crate::error::classify_imap_auth_failure(e.to_string()))
            }
            AuthMethod::OAuth2 { username, .. } => {
                let access_token = (self.password_provider)(username).ok_or_else(|| {
                    NetError::Auth(format!("no oauth access token available for {}", username))
                })?;
                // Build the raw SASL initial response. async-imap will base64-encode
                // whatever we return from `process`, so we pass the unencoded bytes
                // and ignore the public `xoauth2_sasl` (which produces the wire
                // base64 form for callers that need it directly).
                let raw = format!(
                    "user={}\x01auth=Bearer {}\x01\x01",
                    username, access_token
                )
                .into_bytes();
                let _ = xoauth2_sasl; // silence unused import in this scope
                let mut auth = XOAuth2Authenticator { raw, used: false };
                client
                    .authenticate("XOAUTH2", &mut auth)
                    .await
                    .map_err(|(e, _)| crate::error::classify_imap_auth_failure(e.to_string()))
            }
        }
    }

}

fn map_role(path: &str, attrs: &[NameAttribute<'_>]) -> FolderRole {
    for a in attrs {
        match a {
            NameAttribute::Sent => return FolderRole::Sent,
            NameAttribute::Drafts => return FolderRole::Drafts,
            NameAttribute::Trash => return FolderRole::Trash,
            NameAttribute::Junk => return FolderRole::Junk,
            NameAttribute::Archive => return FolderRole::Archive,
            _ => {}
        }
    }
    if path.eq_ignore_ascii_case("INBOX") {
        FolderRole::Inbox
    } else {
        FolderRole::Other
    }
}

/// Whether an IMAP LIST mailbox should be STATUS/SELECT/envelope-synced.
///
/// `listed_noselect` is true when LIST attributes include `\Noselect`.
/// Bare `[Gmail]` is always non-selectable (Gmail hierarchy prefix).
pub fn is_selectable_mailbox(path: &str, listed_noselect: bool) -> bool {
    if listed_noselect {
        return false;
    }
    // Gmail LIST parent; SELECT returns NONEXISTENT even when attrs are missing.
    if path.eq_ignore_ascii_case("[Gmail]") {
        return false;
    }
    true
}

/// Gmail (and similar) "All Mail" paths — huge duplicates of other folders.
pub fn is_all_mail_folder(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with("/all mail")
        || lower.ends_with("/wszystkie")
        || lower == "[gmail]/all mail"
        || lower == "[gmail]/wszystkie"
}

/// Folders included in bulk SyncAccount / SyncAll polls.
///
/// Excludes `\Noselect` / bare `[Gmail]` and All Mail (still syncable on demand
/// when the user opens that folder).
pub fn is_bulk_sync_folder(path: &str) -> bool {
    is_selectable_mailbox(path, false) && !is_all_mail_folder(path)
}

/// Keep a DB folder row after LIST when it appears in the live list and is selectable.
pub fn should_retain_stored_folder(path: &str, listed_paths: &std::collections::HashSet<String>) -> bool {
    listed_paths.contains(path) && is_selectable_mailbox(path, false)
}

fn attrs_include_noselect(attrs: &[NameAttribute<'_>]) -> bool {
    attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect))
}

fn folder_display_name(path: &str, delimiter: Option<&str>) -> String {
    if let Some(d) = delimiter {
        if !d.is_empty() {
            if let Some(idx) = path.rfind(d) {
                return path[idx + d.len()..].to_string();
            }
        }
    }
    path.to_string()
}

fn cow_to_string(c: std::borrow::Cow<'_, str>) -> String {
    c.into_owned()
}

fn convert_address_list(addr: Option<&MpAddress<'_>>) -> Vec<Address> {
    let Some(addr) = addr else {
        return Vec::new();
    };
    match addr {
        MpAddress::List(addrs) => addrs
            .iter()
            .filter_map(|a| {
                a.address.as_ref().map(|email| Address {
                    name: a.name.as_ref().map(|n| n.to_string()),
                    email: email.to_string(),
                })
            })
            .collect(),
        MpAddress::Group(groups) => groups
            .iter()
            .flat_map(|g| g.addresses.iter())
            .filter_map(|a| {
                a.address.as_ref().map(|email| Address {
                    name: a.name.as_ref().map(|n| n.to_string()),
                    email: email.to_string(),
                })
            })
            .collect(),
    }
}

fn extract_message_id_list(value: &HeaderValue<'_>) -> Vec<String> {
    match value {
        HeaderValue::Text(t) => vec![t.to_string()],
        HeaderValue::TextList(list) => list.iter().map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    }
}

fn extract_in_reply_to(value: &HeaderValue<'_>) -> Option<String> {
    match value {
        HeaderValue::Text(t) => Some(t.to_string()),
        HeaderValue::TextList(list) => list.first().map(|s| s.to_string()),
        _ => None,
    }
}

fn parse_headers_from_bytes(bytes: &[u8]) -> Result<MessageHeaders> {
    let parsed = MessageParser::default()
        .parse(bytes)
        .ok_or_else(|| NetError::Parse("could not parse RFC 822 headers".into()))?;

    let date = parsed
        .date()
        .and_then(|dt| Utc.timestamp_opt(dt.to_timestamp(), 0).single())
        .unwrap_or_else(Utc::now);

    Ok(MessageHeaders {
        rfc_message_id: parsed.message_id().map(|s| s.to_string()),
        in_reply_to: extract_in_reply_to(parsed.in_reply_to()),
        references: extract_message_id_list(parsed.references()),
        from: convert_address_list(parsed.from()),
        to: convert_address_list(parsed.to()),
        cc: convert_address_list(parsed.cc()),
        bcc: convert_address_list(parsed.bcc()),
        reply_to: convert_address_list(parsed.reply_to()),
        subject: parsed.subject().unwrap_or("").to_string(),
        date,
    })
}

fn convert_flag(f: &ImapFlag<'_>) -> Option<Flag> {
    match f {
        ImapFlag::Seen => Some(Flag::Seen),
        ImapFlag::Answered => Some(Flag::Answered),
        ImapFlag::Flagged => Some(Flag::Flagged),
        ImapFlag::Deleted => Some(Flag::Deleted),
        ImapFlag::Draft => Some(Flag::Draft),
        ImapFlag::Recent => Some(Flag::Recent),
        ImapFlag::MayCreate => None,
        ImapFlag::Custom(s) => Some(Flag::Custom(s.to_string())),
    }
}

fn flags_to_imap_list(flags: &[Flag]) -> String {
    let inner: Vec<String> = flags.iter().map(|f| f.as_imap_str().to_string()).collect();
    format!("({})", inner.join(" "))
}

/// Walk a fetched BODYSTRUCTURE (the MIME tree, no body bytes) and decide
/// whether the message carries an attachment: any non-text leaf part
/// (`Basic`), an attached message (`message/rfc822`), or a text part marked
/// `Content-Disposition: attachment`. Multipart containers recurse.
fn bodystructure_has_attachments(bs: &BodyStructure) -> bool {
    match bs {
        BodyStructure::Multipart { bodies, .. } => {
            bodies.iter().any(bodystructure_has_attachments)
        }
        // A non-text leaf (image/application/audio/video/...) is an attachment
        // (this also covers inline images in multipart/related).
        BodyStructure::Basic { .. } => true,
        // An attached message/rfc822.
        BodyStructure::Message { .. } => true,
        // Plain text only counts if explicitly dispositioned as an attachment.
        BodyStructure::Text { common, .. } => common
            .disposition
            .as_ref()
            .map(|d| d.ty.eq_ignore_ascii_case("attachment"))
            .unwrap_or(false),
    }
}

/// Detect, from header bytes alone, whether a message likely carries
/// attachments. Uses the top-level Content-Type: a `multipart/mixed` or
/// `multipart/related` container is the standard wrapper when attachments (or
/// inline images) are present. Avoids a body fetch; the exact attachment list
/// replaces this once the full body is fetched. Used as a fallback when the
/// server does not return BODYSTRUCTURE.
fn header_has_attachments(bytes: &[u8]) -> bool {
    let Some(parsed) = MessageParser::default().parse(bytes) else {
        return false;
    };
    if let Some(ct) = parsed.content_type() {
        if ct.ctype().eq_ignore_ascii_case("multipart") {
            if let Some(sub) = ct.subtype() {
                return sub.eq_ignore_ascii_case("mixed") || sub.eq_ignore_ascii_case("related");
            }
        }
    }
    false
}

fn fetch_to_envelope(f: &Fetch) -> Result<EnvelopeFetch> {
    let uid = f
        .uid
        .ok_or_else(|| NetError::Protocol("fetch missing UID".into()))?;
    let header_bytes = f
        .header()
        .ok_or_else(|| NetError::Protocol("fetch missing header".into()))?;
    let headers = parse_headers_from_bytes(header_bytes)?;
    // Prefer BODYSTRUCTURE (exact MIME tree, no body bytes); fall back to the
    // Content-Type header heuristic if the server did not return it.
    let has_attachments = match f.bodystructure() {
        Some(bs) => bodystructure_has_attachments(bs),
        None => header_has_attachments(header_bytes),
    };

    let flags: Vec<Flag> = f.flags().filter_map(|fl| convert_flag(&fl)).collect();
    let size = f.size.unwrap_or(0) as u64;
    let internal_date: DateTime<Utc> = f
        .internal_date()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);

    Ok(EnvelopeFetch {
        uid,
        headers,
        flags,
        size,
        internal_date,
        snippet: String::new(),
        has_attachments,
    })
}

fn save_attachment_temp(filename: &str, data: &[u8]) -> Option<std::path::PathBuf> {
    let tmp = std::env::temp_dir().join("imt-attachments");
    std::fs::create_dir_all(&tmp).ok()?;
    let safe_name = filename
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>();
    let name = if safe_name.is_empty() { "attachment".to_string() } else { safe_name };
    // Use a short random suffix to avoid collisions.
    let id = &uuid::Uuid::new_v4().to_string()[..8];
    let path = tmp.join(format!("{}_{}", id, name));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

fn parse_full_body(bytes: &[u8]) -> Result<MessageBody> {
    let parsed = MessageParser::default()
        .parse(bytes)
        .ok_or_else(|| NetError::Parse("could not parse RFC 822 body".into()))?;

    let text_plain = parsed.body_text(0).map(|c| cow_to_string(c));
    let text_html = parsed.body_html(0).map(|c| cow_to_string(c));

    let mut attachments = Vec::new();
    for (idx, part) in parsed.parts.iter().enumerate() {
        let is_explicit_attachment = part
            .content_disposition()
            .is_some_and(|cd| cd.ctype().eq_ignore_ascii_case("attachment"))
            || part.attachment_name().is_some();
        let is_attachment = match &part.body {
            PartType::Binary(_) | PartType::InlineBinary(_) => true,
            PartType::Text(_) | PartType::Html(_) => is_explicit_attachment,
            _ => false,
        };
        if !is_attachment {
            continue;
        }
        let mime = part
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let filename = part
            .attachment_name()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let raw_bytes: &[u8] = match &part.body {
            PartType::Binary(b) => b.as_ref(),
            PartType::InlineBinary(b) => b.as_ref(),
            PartType::Text(t) => t.as_bytes(),
            PartType::Html(h) => h.as_bytes(),
            _ => &[],
        };
        let size = raw_bytes.len() as u64;
        let inline = matches!(part.body, PartType::InlineBinary(_));
        // Save all attachments to temp so they can be viewed or saved later.
        let temp_path = save_attachment_temp(&filename, raw_bytes);
        attachments.push(Attachment {
            filename,
            mime_type: mime,
            size,
            part_id: idx.to_string(),
            content_id: part.content_id().map(|s| s.to_string()),
            inline,
            temp_path,
        });
    }

    Ok(MessageBody {
        text_plain,
        text_html,
        attachments,
    })
}

#[async_trait]
impl MailBackend for ImapBackend {
    async fn connect(&mut self) -> Result<()> {
        if matches!(self.account.imap.tls, imt_core::Tls::None) {
            tracing::warn!(
                target: "imt-net::imap",
                "IMAP connection to {} is using PLAINTEXT (Tls::None) - credentials transmitted unencrypted",
                self.account.imap.host
            );
        }
        let mut session = self.open_session().await?;
        // Probe IDLE capability once at connect time so later `idle()` calls can
        // pick the push or polling implementation without an extra round-trip.
        let (has_idle, has_move, has_uidplus) = match session.capabilities().await {
            Ok(caps) => (caps.has_str("IDLE"), caps.has_str("MOVE"), caps.has_str("UIDPLUS")),
            Err(e) => {
                tracing::debug!(error = %e, "CAPABILITY probe failed; assuming no IDLE/MOVE/UIDPLUS");
                (false, false, false)
            }
        };
        *self.has_idle.lock().await = Some(has_idle);
        *self.has_move.lock().await = Some(has_move);
        *self.has_uidplus.lock().await = Some(has_uidplus);
        *self.session.lock().await = SessionSlot::Owned(Box::new(session));
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        let mut guard = self.session.lock().await;
        if let SessionSlot::Owned(mut s) = std::mem::replace(&mut *guard, SessionSlot::Empty) {
            let _ = s.logout().await;
        }
        Ok(())
    }

    async fn list_folders(&mut self) -> Result<Vec<FolderInfo>> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;

        let stream = session
            .list(Some(""), Some("*"))
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;
        let names: Vec<Name> = stream
            .try_collect()
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let mut out = Vec::with_capacity(names.len());
        for n in &names {
            let path = n.name().to_string();
            let noselect = attrs_include_noselect(n.attributes());
            if !is_selectable_mailbox(&path, noselect) {
                continue;
            }
            let role = map_role(&path, n.attributes());
            let display = folder_display_name(&path, n.delimiter());

            let status_res = session
                .status(&path, "(MESSAGES UNSEEN UIDVALIDITY UIDNEXT)")
                .await;
            let (uid_validity, uid_next, message_count, unread_count) = match status_res {
                Ok(mb) => (
                    mb.uid_validity.unwrap_or(0),
                    mb.uid_next.unwrap_or(0),
                    mb.exists,
                    mb.unseen.unwrap_or(0),
                ),
                Err(_) => (0, 0, 0, 0),
            };

            out.push(FolderInfo {
                path,
                name: display,
                role,
                uid_validity,
                uid_next,
                message_count,
                unread_count,
            });
        }
        Ok(out)
    }

    async fn select_folder(&mut self, path: &str) -> Result<FolderState> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        let mb = session
            .select(path)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;
        Ok(FolderState {
            uid_validity: mb.uid_validity.unwrap_or(0),
            uid_next: mb.uid_next.unwrap_or(0),
            exists: mb.exists,
            unseen: mb.unseen.unwrap_or(0),
        })
    }

    async fn fetch_envelopes(
        &mut self,
        folder: &str,
        uid_range: UidRange,
    ) -> Result<Vec<EnvelopeFetch>> {
        let set = uid_range.to_imap_set();
        if set.is_empty() {
            return Ok(Vec::new());
        }

        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;

        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let stream = session
            .uid_fetch(
                set,
                "(UID FLAGS RFC822.SIZE INTERNALDATE BODYSTRUCTURE BODY.PEEK[HEADER])",
            )
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;
        let fetches: Vec<Fetch> = stream
            .try_collect()
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let mut out = Vec::with_capacity(fetches.len());
        for f in &fetches {
            out.push(fetch_to_envelope(f)?);
        }
        Ok(out)
    }

    async fn fetch_body(&mut self, folder: &str, uid: u32) -> Result<MessageBody> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;

        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let stream = session
            .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;
        let fetches: Vec<Fetch> = stream
            .try_collect()
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        let f = fetches
            .first()
            .ok_or(NetError::UidNotFound(uid))?;
        let body_bytes = f
            .body()
            .ok_or_else(|| NetError::Protocol("fetch missing body".into()))?;
        parse_full_body(body_bytes)
    }

    async fn existing_uids(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<std::collections::HashSet<u32>> {
        use std::collections::HashSet;

        let mut present = HashSet::new();
        if uids.is_empty() {
            return Ok(present);
        }

        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;

        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        // Compress contiguous UIDs into compact IMAP ranges (`start:end`) and
        // batch tokens so each command stays well under IMAP line-length limits.
        const MAX_UID_SET_BYTES: usize = 1024;
        let runs = crate::backend::compress_uid_runs(uids);
        let mut set = String::new();
        let mut batches = Vec::new();
        for (start, end) in runs {
            let token = crate::backend::format_uid_run(start, end);
            if !set.is_empty() && set.len() + 1 + token.len() > MAX_UID_SET_BYTES {
                batches.push(std::mem::take(&mut set));
            }
            if !set.is_empty() {
                set.push(',');
            }
            set.push_str(&token);
        }
        if !set.is_empty() {
            batches.push(set);
        }

        for batch in batches {
            let stream = session
                .uid_fetch(batch, "(UID)")
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
            let fetches: Vec<Fetch> = stream
                .try_collect()
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
            for f in fetches {
                if let Some(u) = f.uid {
                    present.insert(u);
                }
            }
        }
        Ok(present)
    }

    async fn set_flags(
        &mut self,
        folder: &str,
        uid: u32,
        add: &[Flag],
        remove: &[Flag],
    ) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;

        if !add.is_empty() {
            let q = format!("+FLAGS.SILENT {}", flags_to_imap_list(add));
            let stream = session
                .uid_store(uid.to_string(), q)
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
            let _: Vec<_> = stream
                .try_collect()
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
        }
        if !remove.is_empty() {
            let q = format!("-FLAGS.SILENT {}", flags_to_imap_list(remove));
            let stream = session
                .uid_store(uid.to_string(), q)
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
            let _: Vec<_> = stream
                .try_collect()
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
        }
        Ok(())
    }

    async fn append(
        &mut self,
        folder: &str,
        raw_rfc822: &[u8],
        flags: &[Flag],
    ) -> Result<u32> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        let flag_str = if flags.is_empty() {
            None
        } else {
            Some(flags_to_imap_list(flags))
        };
        session
            .append(folder, flag_str.as_deref(), None, raw_rfc822)
            .await
            .map_err(|e| NetError::Protocol(e.to_string()))?;
        // async-imap 0.10's `append` does not surface the OK response, so we
        // cannot extract APPENDUID without reimplementing the command. Return 0
        // and let the caller treat that as "unknown" and resync via UIDNEXT.
        tracing::debug!(folder, "APPEND ok; APPENDUID not extracted in this build");
        Ok(0)
    }

    async fn move_uid(
        &mut self,
        folder: &str,
        uid: u32,
        dest_folder: &str,
    ) -> Result<()> {
        let supports_move = self.has_move.lock().await.unwrap_or(false);
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(format!("select {}: {}", folder, e)))?;

        if supports_move {
            session
                .uid_mv(uid.to_string(), dest_folder)
                .await
                .map_err(|e| NetError::Protocol(format!("uid move: {}", e)))?;
        } else {
            session
                .uid_copy(uid.to_string(), dest_folder)
                .await
                .map_err(|e| NetError::Protocol(format!("uid copy: {}", e)))?;
            let stream = session
                .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
                .await
                .map_err(|e| NetError::Protocol(format!("store deleted: {}", e)))?;
            let _: Vec<_> = stream
                .try_collect()
                .await
                .map_err(|e| NetError::Protocol(format!("store drain: {}", e)))?;
            let _stream = session
                .expunge()
                .await
                .map_err(|e| NetError::Protocol(format!("expunge: {}", e)))?;
        }
        Ok(())
    }

    async fn expunge_folder(&mut self, folder: &str) -> Result<()> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(format!("select {}: {}", folder, e)))?;
        let stream = session
            .uid_store("1:*", "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(|e| NetError::Protocol(format!("store deleted (all): {}", e)))?;
        let _: Vec<_> = stream
            .try_collect()
            .await
            .map_err(|e| NetError::Protocol(format!("store drain: {}", e)))?;
        let _stream = session
            .expunge()
            .await
            .map_err(|e| NetError::Protocol(format!("expunge: {}", e)))?;
        Ok(())
    }

    async fn delete_uid(&mut self, folder: &str, uid: u32) -> Result<()> {
        let supports_uidplus = self.has_uidplus.lock().await.unwrap_or(false);
        let mut guard = self.session.lock().await;
        let session = guard.as_mut_owned()?;
        session
            .select(folder)
            .await
            .map_err(|e| NetError::Protocol(format!("select {}: {}", folder, e)))?;
        let stream = session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(|e| NetError::Protocol(format!("store deleted: {}", e)))?;
        let _: Vec<_> = stream
            .try_collect()
            .await
            .map_err(|e| NetError::Protocol(format!("store drain: {}", e)))?;
        if supports_uidplus {
            // UID EXPUNGE removes only this message, leaving any other messages
            // a concurrent client may have marked \Deleted untouched.
            let stream = session
                .uid_expunge(uid.to_string())
                .await
                .map_err(|e| NetError::Protocol(format!("uid expunge: {}", e)))?;
            let _: Vec<_> = stream
                .try_collect()
                .await
                .map_err(|e| NetError::Protocol(format!("uid expunge drain: {}", e)))?;
        } else {
            let _stream = session
                .expunge()
                .await
                .map_err(|e| NetError::Protocol(format!("expunge: {}", e)))?;
        }
        Ok(())
    }

    async fn idle(&mut self, folder: &str) -> Result<IdleHandle> {
        // SELECT first so the IDLE applies to the right mailbox.
        {
            let mut guard = self.session.lock().await;
            let session = guard.as_mut_owned()?;
            session
                .select(folder)
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
        }

        let supports_idle = self.has_idle.lock().await.unwrap_or(false);

        if supports_idle {
            // Move the session into an IDLE handle. Mark the slot as InIdle so
            // any concurrent commands return a clear error.
            let session_box = {
                let mut guard = self.session.lock().await;
                let owned = guard.take_owned()?;
                *guard = SessionSlot::InIdle;
                owned
            };
            while session_box.unsolicited_responses.try_recv().is_ok() {}
            let session = *session_box;
            let mut handle = session.idle();
            if let Err(e) = handle.init().await {
                let mut guard = self.session.lock().await;
                *guard = SessionSlot::Empty;
                drop(handle);
                return Err(NetError::Protocol(format!("IDLE init: {}", e)));
            }
            let push = PushIdle {
                handle: Some(handle),
                session_slot: Arc::clone(&self.session),
                last_idle_started: tokio::time::Instant::now(),
            };
            tracing::debug!(folder, "IDLE push session started");
            Ok(IdleHandle {
                inner: Box::new(push),
            })
        } else {
            tracing::debug!(folder, "IDLE not advertised; using STATUS polling");
            let inner = PollingIdle {
                session: Arc::clone(&self.session),
                folder: folder.to_string(),
                ticker: interval(Duration::from_secs(30)),
                last_exists: 0,
                primed: false,
            };
            Ok(IdleHandle {
                inner: Box::new(inner),
            })
        }
    }
}

/// Push-based IDLE handle that owns the session for the duration of the IDLE.
struct PushIdle {
    handle: Option<ImapIdleHandle<ImapStream>>,
    session_slot: Arc<Mutex<SessionSlot>>,
    last_idle_started: tokio::time::Instant,
}

impl PushIdle {
    /// Renew IDLE every 28 minutes per RFC 2177 to avoid being logged off.
    async fn maybe_renew(&mut self) -> Result<()> {
        const RENEW_AFTER: Duration = Duration::from_secs(28 * 60);
        if self.last_idle_started.elapsed() < RENEW_AFTER {
            return Ok(());
        }
        let h = self
            .handle
            .take()
            .ok_or_else(|| NetError::other("idle handle gone"))?;
        let session = h
            .done()
            .await
            .map_err(|e| NetError::Protocol(format!("IDLE done for renew: {}", e)))?;
        while session.unsolicited_responses.try_recv().is_ok() {}
        let mut new_handle = session.idle();
        new_handle
            .init()
            .await
            .map_err(|e| NetError::Protocol(format!("IDLE re-init: {}", e)))?;
        self.handle = Some(new_handle);
        self.last_idle_started = tokio::time::Instant::now();
        Ok(())
    }
}

#[async_trait]
impl IdleHandleImpl for PushIdle {
    async fn next_event(&mut self) -> Result<IdleEvent> {
        const KEEPALIVE: Duration = Duration::from_secs(60);
        loop {
            self.maybe_renew().await?;
            let handle = self
                .handle
                .as_mut()
                .ok_or_else(|| NetError::other("idle handle gone"))?;

            let (fut, _stop) = handle.wait_with_timeout(KEEPALIVE);
            match fut.await {
                Ok(IdleResponse::NewData(data)) => {
                    let ev = match data.parsed() {
                        ImapResponse::MailboxData(MailboxDatum::Exists(n)) => {
                            Some(IdleEvent::Exists(*n))
                        }
                        ImapResponse::Expunge(n) => Some(IdleEvent::Expunge(*n)),
                        ImapResponse::Fetch(seq, _) => Some(IdleEvent::Flags(*seq)),
                        _ => None,
                    };
                    if let Some(ev) = ev {
                        return Ok(ev);
                    }
                    continue;
                }
                Ok(IdleResponse::ManualInterrupt) => continue,
                Ok(IdleResponse::Timeout) => continue,
                Err(e) => {
                    return Err(NetError::Protocol(format!("IDLE wait: {}", e)));
                }
            }
        }
    }

    async fn terminate(mut self: Box<Self>) -> Result<()> {
        if let Some(h) = self.handle.take() {
            match timeout(Duration::from_secs(10), h.done()).await {
                Ok(Ok(session)) => {
                    let mut guard = self.session_slot.lock().await;
                    *guard = SessionSlot::Owned(Box::new(session));
                }
                Ok(Err(e)) => {
                    let mut guard = self.session_slot.lock().await;
                    *guard = SessionSlot::Empty;
                    return Err(NetError::Protocol(format!("IDLE done: {}", e)));
                }
                Err(_) => {
                    let mut guard = self.session_slot.lock().await;
                    *guard = SessionSlot::Empty;
                    return Err(NetError::Protocol("IDLE done timed out".into()));
                }
            }
        }
        Ok(())
    }
}

/// Polling fallback used when the server does not advertise IDLE.
struct PollingIdle {
    session: Arc<Mutex<SessionSlot>>,
    folder: String,
    ticker: tokio::time::Interval,
    last_exists: u32,
    primed: bool,
}

#[async_trait]
impl IdleHandleImpl for PollingIdle {
    async fn next_event(&mut self) -> Result<IdleEvent> {
        loop {
            self.ticker.tick().await;
            let mut guard = self.session.lock().await;
            let session = guard.as_mut_owned()?;
            let mb = session
                .status(&self.folder, "(MESSAGES)")
                .await
                .map_err(|e| NetError::Protocol(e.to_string()))?;
            if !self.primed {
                self.last_exists = mb.exists;
                self.primed = true;
                continue;
            }
            if mb.exists != self.last_exists {
                self.last_exists = mb.exists;
                return Ok(IdleEvent::Exists(mb.exists));
            }
        }
    }

    async fn terminate(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}


#[cfg(test)]
mod attach_detect_tests {
    use super::header_has_attachments;

    #[test]
    fn multipart_mixed_has_attachments() {
        let h = b"From: a@b.com\r\nTo: c@d.com\r\nSubject: x\r\nContent-Type: multipart/mixed; boundary=\"xx\"\r\n\r\n";
        assert!(header_has_attachments(h));
    }

    #[test]
    fn multipart_related_has_attachments() {
        let h = b"Subject: x\r\nContent-Type: multipart/related; boundary=\"xx\"\r\n\r\n";
        assert!(header_has_attachments(h));
    }

    #[test]
    fn plain_and_alternative_have_none() {
        let plain = b"Subject: x\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n";
        assert!(!header_has_attachments(plain));
        let alt = b"Subject: x\r\nContent-Type: multipart/alternative; boundary=\"xx\"\r\n\r\n";
        assert!(!header_has_attachments(alt));
        let none = b"Subject: x\r\n\r\n";
        assert!(!header_has_attachments(none));
    }

    #[test]
    fn parse_full_body_extracts_text_csv_attachment_and_preserves_plain_body() {
        // Verifies that text/* attachment parts are extracted into MessageBody.attachments with temp bytes.
        let raw = given_multipart_email_with_csv_attachment();
        let body = super::parse_full_body(raw).expect("parse_full_body");
        then_csv_attachment_is_extracted(&body, "a,b\n1,2");
    }

    fn given_multipart_email_with_csv_attachment() -> &'static [u8] {
        concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: Data\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n",
            "\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Hello body\r\n",
            "--b1\r\n",
            "Content-Type: text/csv; name=\"report.csv\"\r\n",
            "Content-Disposition: attachment; filename=\"report.csv\"\r\n",
            "\r\n",
            "a,b\n1,2\n",
            "--b1--\r\n",
        )
        .as_bytes()
    }

    fn then_csv_attachment_is_extracted(body: &imt_core::MessageBody, expected: &str) {
        assert_eq!(body.text_plain.as_deref().map(str::trim), Some("Hello body"));
        assert_eq!(body.attachments.len(), 1);
        let att = &body.attachments[0];
        assert_eq!(att.filename, "report.csv");
        assert_eq!(att.mime_type, "text/csv");
        let path = att.temp_path.as_ref().expect("temp_path written");
        let saved = std::fs::read_to_string(path).expect("read temp attachment");
        assert_eq!(saved, expected);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod selectable_mailbox_tests {
    use std::collections::HashSet;

    use super::{
        is_bulk_sync_folder, is_selectable_mailbox, should_retain_stored_folder,
    };

    #[test]
    fn noselect_attribute_is_not_selectable() {
        // Given: LIST marks the mailbox \Noselect
        let path = "[Gmail]";

        // When: selectability is checked
        let ok = is_selectable_mailbox(path, true);

        // Then: it must not be STATUS/SELECT/synced
        assert!(!ok);
    }

    #[test]
    fn bare_gmail_prefix_is_not_selectable_without_attr() {
        // Given: bare [Gmail] hierarchy prefix with no \Noselect flag in attrs
        let path = "[Gmail]";

        // When: selectability is checked
        let ok = is_selectable_mailbox(path, false);

        // Then: hard-skip still applies
        assert!(!ok);
    }

    #[test]
    fn gmail_child_and_inbox_remain_selectable() {
        // Given: selectable children / inbox
        // When / Then:
        assert!(is_selectable_mailbox("[Gmail]/Spam", false));
        assert!(is_selectable_mailbox("[Gmail]/All Mail", false));
        assert!(is_selectable_mailbox("INBOX", false));
    }

    #[test]
    fn all_mail_is_excluded_from_bulk_sync() {
        // Given: Gmail All Mail (EN / PL)
        // When / Then: selectable on demand, but not in SyncAll / SyncAccount polls
        assert!(is_selectable_mailbox("[Gmail]/All Mail", false));
        assert!(!is_bulk_sync_folder("[Gmail]/All Mail"));
        assert!(!is_bulk_sync_folder("[Gmail]/Wszystkie"));
        assert!(is_bulk_sync_folder("INBOX"));
        assert!(!is_bulk_sync_folder("[Gmail]"));
    }

    #[test]
    fn leftover_gmail_parent_is_not_retained_after_list() {
        // Given: LIST no longer returns bare [Gmail]; DB still has the row
        let listed: HashSet<String> = ["INBOX".into(), "[Gmail]/Spam".into()]
            .into_iter()
            .collect();

        // When / Then:
        assert!(!should_retain_stored_folder("[Gmail]", &listed));
        assert!(should_retain_stored_folder("INBOX", &listed));
        assert!(!should_retain_stored_folder("Vanished", &listed));
    }
}
