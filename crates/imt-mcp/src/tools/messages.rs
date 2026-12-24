use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;
use imt_core::{Attachment, Flag, FolderId, Message, MessageBody, MessageId};
use imt_store::MessageRepo;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::protocol::tool_ok;
use crate::McpContext;

/// Maximum attachment size (in bytes) returned inline as UTF-8 text when `save_path` is omitted.
const MAX_INLINE_BYTES: u64 = 256 * 1024;

pub async fn list_messages(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let folder_id_str = params
        .get("folder_id")
        .and_then(|v| v.as_str())
        .context("missing required parameter: folder_id")?;

    let limit = params
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50) as u32;

    let offset = params
        .get("offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let folder_uuid = Uuid::parse_str(folder_id_str)
        .with_context(|| format!("invalid folder_id UUID: {folder_id_str}"))?;
    let folder_id = FolderId(folder_uuid);

    let messages = MessageRepo::new(ctx.db.pool())
        .list_by_folder(folder_id, limit, offset)
        .await
        .context("failed to list messages")?;

    let items: Vec<Value> = messages
        .iter()
        .map(|m| {
            let from = format_addresses(&m.headers.from);
            let flags = format_flags(&m.flags);
            json!({
                "id": m.id.0.to_string(),
                "subject": m.headers.subject,
                "from": from,
                "date": m.internal_date.to_rfc3339(),
                "snippet": m.snippet,
                "flags": flags,
                "size": m.size,
                "has_body": m.body.is_some(),
            })
        })
        .collect();

    let text = serde_json::to_string_pretty(&items).context("failed to serialize messages")?;
    Ok(tool_ok(text))
}

pub async fn read_message(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let message_id = parse_message_id(&params)?;

    read_message_with(
        message_id,
        |id| async move {
            MessageRepo::new(ctx.db.pool())
                .get(id)
                .await
                .context("failed to fetch message")
        },
        |id| async move {
            ctx.engine
                .fetch_body(id)
                .await
                .context("failed to fetch message body from IMAP")
        },
    )
    .await
}

fn parse_message_id(params: &Value) -> anyhow::Result<MessageId> {
    let message_id_str = params
        .get("message_id")
        .and_then(|v| v.as_str())
        .context("missing required parameter: message_id")?;

    let message_uuid = Uuid::parse_str(message_id_str)
        .with_context(|| format!("invalid message_id UUID: {message_id_str}"))?;
    Ok(MessageId(message_uuid))
}

async fn read_message_with<GetMsg, GetMsgFut, FetchBody, FetchBodyFut>(
    message_id: MessageId,
    mut get_msg: GetMsg,
    fetch_body: FetchBody,
) -> anyhow::Result<Value>
where
    GetMsg: FnMut(MessageId) -> GetMsgFut,
    GetMsgFut: Future<Output = anyhow::Result<Message>>,
    FetchBody: FnOnce(MessageId) -> FetchBodyFut,
    FetchBodyFut: Future<Output = anyhow::Result<MessageBody>>,
{
    // Initial fetch to check if body is present
    let msg = get_msg(message_id).await?;

    // If no body cached, fetch from IMAP and re-read
    let msg = if msg.body.is_none() {
        fetch_body(message_id).await?;

        let refetched = get_msg(message_id)
            .await
            .context("failed to re-fetch message after body fetch")?;

        if refetched.body.is_none() {
            return Err(anyhow::anyhow!("body fetch returned no content"));
        }
        refetched
    } else {
        msg
    };

    let body_text = msg
        .body
        .as_ref()
        .and_then(|b| b.text_plain.as_deref())
        .unwrap_or("");

    let body_html = msg
        .body
        .as_ref()
        .and_then(|b| b.text_html.as_deref())
        .unwrap_or("");

    let attachments: Vec<Value> = msg
        .body
        .as_ref()
        .map(|b| format_attachments(&b.attachments))
        .unwrap_or_default();

    let result = json!({
        "id": msg.id.0.to_string(),
        "subject": msg.headers.subject,
        "from": format_addresses(&msg.headers.from),
        "to": format_addresses(&msg.headers.to),
        "cc": format_addresses(&msg.headers.cc),
        "date": msg.internal_date.to_rfc3339(),
        "flags": format_flags(&msg.flags),
        "body_text": body_text,
        "body_html": body_html,
        "snippet": msg.snippet,
        "attachments": attachments,
    });

    let text = serde_json::to_string_pretty(&result).context("failed to serialize message")?;
    Ok(tool_ok(text))
}

pub async fn download_attachment(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    download_attachment_with(params, |id| async move {
        ctx.engine
            .fetch_body(id)
            .await
            .context("failed to fetch message body from IMAP")
    })
    .await
}

struct DownloadAttachmentArgs {
    message_id: MessageId,
    attachment_index: Option<usize>,
    part_id: Option<String>,
    save_path: Option<PathBuf>,
}

fn parse_download_args(params: &Value) -> anyhow::Result<DownloadAttachmentArgs> {
    let message_id = parse_message_id(params)?;

    let attachment_index = match params.get("attachment_index") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .context("attachment_index must be a non-negative integer")?;
            Some(usize::try_from(n).context("attachment_index out of range")?)
        }
    };

    let part_id = match params.get("part_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("part_id must be a non-empty string")?;
            Some(s.to_string())
        }
    };

    if attachment_index.is_none() && part_id.is_none() {
        return Err(anyhow::anyhow!(
            "missing attachment selector: provide attachment_index or part_id"
        ));
    }

    let save_path = match params.get("save_path") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("save_path must be a non-empty string")?;
            Some(PathBuf::from(s))
        }
    };

    Ok(DownloadAttachmentArgs {
        message_id,
        attachment_index,
        part_id,
        save_path,
    })
}

fn select_attachment<'a>(
    attachments: &'a [Attachment],
    attachment_index: Option<usize>,
    part_id: Option<&str>,
) -> anyhow::Result<(usize, &'a Attachment)> {
    match (attachment_index, part_id) {
        (Some(idx), maybe_pid) => {
            let att = attachments.get(idx).ok_or_else(|| {
                anyhow::anyhow!(
                    "attachment_index {idx} out of range (message has {} attachment(s))",
                    attachments.len()
                )
            })?;
            if let Some(pid) = maybe_pid {
                if att.part_id != pid {
                    return Err(anyhow::anyhow!(
                        "attachment_index {idx} has part_id '{}', which does not match requested part_id '{pid}'",
                        att.part_id
                    ));
                }
            }
            Ok((idx, att))
        }
        (None, Some(pid)) => attachments
            .iter()
            .enumerate()
            .find(|(_, a)| a.part_id == pid)
            .ok_or_else(|| anyhow::anyhow!("no attachment found with part_id '{pid}'")),
        (None, None) => Err(anyhow::anyhow!(
            "missing attachment selector: provide attachment_index or part_id"
        )),
    }
}

async fn download_attachment_with<FetchBody, FetchBodyFut>(
    params: Value,
    fetch_body: FetchBody,
) -> anyhow::Result<Value>
where
    FetchBody: FnOnce(MessageId) -> FetchBodyFut,
    FetchBodyFut: Future<Output = anyhow::Result<MessageBody>>,
{
    let args = parse_download_args(&params)?;
    let body = fetch_body(args.message_id).await?;

    let (index, att) = select_attachment(
        &body.attachments,
        args.attachment_index,
        args.part_id.as_deref(),
    )?;

    let src_path = att.temp_path.as_deref().ok_or_else(|| {
        anyhow::anyhow!("attachment data unavailable after body fetch")
    })?;

    let mut result = json!({
        "message_id": args.message_id.0.to_string(),
        "index": index,
        "part_id": att.part_id,
        "filename": att.filename,
        "content_type": att.mime_type,
        "size": att.size,
    });

    if let Some(target) = args.save_path {
        let dest = save_attachment_to_path(src_path, &target, &att.filename)?;
        result["saved_path"] = json!(dest.to_string_lossy());
    } else {
        populate_inline_or_temp_result(&mut result, src_path, &att.mime_type)?;
    }

    let text =
        serde_json::to_string_pretty(&result).context("failed to serialize attachment result")?;
    Ok(tool_ok(text))
}

fn save_attachment_to_path(
    src_path: &Path,
    target: &Path,
    filename: &str,
) -> anyhow::Result<PathBuf> {
    let dest = resolve_save_destination(target, filename);
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    std::fs::copy(src_path, &dest)
        .with_context(|| format!("failed to save attachment to {}", dest.display()))?;
    Ok(dest)
}

fn populate_inline_or_temp_result(
    result: &mut Value,
    src_path: &Path,
    mime_type: &str,
) -> anyhow::Result<()> {
    let file_size = std::fs::metadata(src_path)
        .with_context(|| format!("failed to stat downloaded attachment {}", src_path.display()))?
        .len();

    if !is_inline_text_mime(mime_type) {
        result["saved_path"] = json!(src_path.to_string_lossy());
        result["inline_omitted_reason"] =
            json!("binary content; pass save_path to copy to a custom location");
        return Ok(());
    }

    if file_size > MAX_INLINE_BYTES {
        result["saved_path"] = json!(src_path.to_string_lossy());
        result["inline_omitted_reason"] = json!(format!(
            "exceeds inline size limit ({MAX_INLINE_BYTES} bytes); pass save_path to copy to a custom location"
        ));
        return Ok(());
    }

    let bytes = std::fs::read(src_path)
        .with_context(|| format!("failed to read downloaded attachment {}", src_path.display()))?;
    match String::from_utf8(bytes) {
        Ok(text) => {
            result["encoding"] = json!("utf-8");
            result["content"] = json!(text);
        }
        Err(_) => {
            result["saved_path"] = json!(src_path.to_string_lossy());
            result["inline_omitted_reason"] =
                json!("binary/non-UTF-8 content; pass save_path to copy to a custom location");
        }
    }
    Ok(())
}

fn format_attachments(attachments: &[Attachment]) -> Vec<Value> {
    attachments
        .iter()
        .enumerate()
        .map(|(index, a)| {
            json!({
                "index": index,
                "part_id": a.part_id,
                "filename": a.filename,
                "content_type": a.mime_type,
                "size": a.size,
                "inline": a.inline,
                "content_id": a.content_id,
            })
        })
        .collect()
}

fn is_inline_text_mime(mime_type: &str) -> bool {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/csv"
                | "application/toml"
        )
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

fn sanitize_filename(filename: &str) -> String {
    let leaf = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let safe: String = leaf
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = safe.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "attachment".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_save_destination(target: &Path, filename: &str) -> PathBuf {
    let raw = target.to_string_lossy();
    let ends_with_sep = raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR);
    if target.is_dir() || ends_with_sep {
        target.join(sanitize_filename(filename))
    } else {
        target.to_path_buf()
    }
}

fn format_addresses(addrs: &[imt_core::Address]) -> String {
    addrs
        .iter()
        .map(|a| a.format())
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_flags(flags: &[Flag]) -> Vec<String> {
    flags
        .iter()
        .map(|f| match f {
            Flag::Seen => "Seen".to_string(),
            Flag::Answered => "Answered".to_string(),
            Flag::Flagged => "Flagged".to_string(),
            Flag::Deleted => "Deleted".to_string(),
            Flag::Draft => "Draft".to_string(),
            Flag::Recent => "Recent".to_string(),
            Flag::Custom(s) => s.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use imt_core::{AccountId, Address, Attachment, MessageHeaders, Uid};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // --- High-level Given / When / Then tests ---

    #[tokio::test]
    async fn read_message_returns_cached_attachment_metadata() {
        // Verifies that read_message exposes attachment metadata for a cached message without fetching from IMAP.
        let env = given_cached_message_with_attachments(vec![sample_pdf_attachment(None)]);
        let payload = when_read_message_is_called(&env).await;
        then_attachment_metadata_matches(&payload, &env, 0);
    }

    #[tokio::test]
    async fn read_message_fetches_uncached_body_from_imap_and_returns_attachments() {
        // Verifies that read_message fetches an uncached body from IMAP and returns its attachment metadata.
        let env = given_uncached_message_with_remote_attachments(vec![sample_pdf_attachment(None)]);
        let payload = when_read_message_is_called(&env).await;
        then_attachment_metadata_matches(&payload, &env, 1);
    }

    #[tokio::test]
    async fn read_message_returns_empty_attachments_when_none_exist() {
        // Verifies that read_message includes an empty attachments array when a message has no attachments.
        let env = given_cached_message_with_attachments(vec![]);
        let payload = when_read_message_is_called(&env).await;
        then_attachments_list_is_empty(&payload);
    }

    #[tokio::test]
    async fn download_attachment_saves_binary_attachment_to_file_path() {
        // Verifies that download_attachment copies a binary attachment selected by index to the requested save_path.
        let (env, dest) = given_download_env_with_file_target(b"%PDF-1.7 binary", "report.pdf", "application/pdf");
        let payload = when_download_attachment_by_index(&env, 0, Some(&dest)).await;
        then_attachment_is_saved_with_bytes(&payload, &dest, b"%PDF-1.7 binary");
    }

    #[tokio::test]
    async fn download_attachment_saves_into_directory_using_filename() {
        // Verifies that download_attachment selected by part_id writes into save_path/<filename> when save_path is a directory.
        let (env, dir) = given_download_env_with_dir_target(b"a,b\n1,2\n", "data.csv", "text/csv");
        let payload = when_download_attachment_by_part_id(&env, "2", Some(&dir)).await;
        then_attachment_is_saved_with_bytes(&payload, &dir.join("data.csv"), b"a,b\n1,2\n");
    }

    #[tokio::test]
    async fn download_attachment_returns_inline_utf8_content_for_small_text_attachment() {
        // Verifies that download_attachment without save_path returns inline UTF-8 content for small text files.
        let env = given_download_env(b"hello attachment", "note.txt", "text/plain");
        let payload = when_download_attachment_by_index(&env, 0, None).await;
        then_inline_text_content_matches(&payload, "hello attachment");
    }

    #[tokio::test]
    async fn download_attachment_omits_inline_content_for_binary_attachment_without_save_path() {
        // Verifies that download_attachment without save_path does not inline binary bytes and returns saved_path instead.
        let env = given_download_env(&[0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF], "image.png", "image/png");
        let payload = when_download_attachment_by_index(&env, 0, None).await;
        then_inline_content_is_omitted_with_saved_path(&payload, "binary");
    }

    #[tokio::test]
    async fn download_attachment_omits_inline_content_for_large_text_attachment_without_save_path() {
        // Verifies that download_attachment without save_path does not inline text larger than the inline cap.
        let env = given_download_env(&vec![b'a'; 300 * 1024], "big.txt", "text/plain");
        let payload = when_download_attachment_by_index(&env, 0, None).await;
        then_inline_content_is_omitted_with_saved_path(&payload, "size");
    }

    #[tokio::test]
    async fn download_attachment_rejects_missing_selector() {
        // Verifies that download_attachment fails cleanly when neither attachment_index nor part_id is provided.
        let env = given_download_env(b"hi", "a.txt", "text/plain");
        let err = when_download_attachment_fails(&env, json!({ "message_id": env.message_id.0.to_string() })).await;
        then_error_mentions(&err, "attachment_index");
    }

    #[tokio::test]
    async fn download_attachment_rejects_out_of_range_index() {
        // Verifies that download_attachment fails cleanly when attachment_index is out of bounds.
        let env = given_download_env(b"hi", "a.txt", "text/plain");
        let err = when_download_attachment_fails(&env, json!({ "message_id": env.message_id.0.to_string(), "attachment_index": 5 })).await;
        then_error_mentions(&err, "out of range");
    }

    #[tokio::test]
    async fn download_attachment_rejects_mismatched_index_and_part_id() {
        // Verifies that download_attachment fails when both attachment_index and part_id are supplied and disagree.
        let env = given_download_env(b"hi", "a.txt", "text/plain");
        let err = when_download_attachment_fails(&env, json!({ "message_id": env.message_id.0.to_string(), "attachment_index": 0, "part_id": "99" })).await;
        then_error_mentions(&err, "does not match");
    }

    #[tokio::test]
    async fn download_attachment_sanitizes_directory_traversal_filename() {
        // Verifies that saving into a directory strips traversal segments from an untrusted attachment filename.
        let (env, dir) = given_download_env_with_dir_target(b"safe", "../../evil.txt", "text/plain");
        let payload = when_download_attachment_by_index(&env, 0, Some(&dir)).await;
        then_attachment_is_saved_with_bytes(&payload, &dir.join("evil.txt"), b"safe");
    }

    #[tokio::test]
    async fn download_attachment_creates_nonexistent_directory_when_save_path_has_trailing_slash() {
        // Verifies that a non-existent save_path ending in '/' is created as a directory and saves <filename> inside it.
        let (env, dir) = given_download_env_with_nonexistent_dir_target(b"csv-data", "out.csv", "text/csv");
        let payload = when_download_attachment_with_raw_save_path(&env, 0, &format!("{}/", dir.display())).await;
        then_attachment_is_saved_with_bytes(&payload, &dir.join("out.csv"), b"csv-data");
    }

    #[tokio::test]
    async fn download_attachment_omits_inline_content_for_non_utf8_text_attachment() {
        // Verifies that invalid UTF-8 bytes with a text/* MIME type fall back to saved_path + inline_omitted_reason.
        let env = given_download_env(&[0xFF, 0xFE, 0x80], "latin1.txt", "text/plain");
        let payload = when_download_attachment_by_index(&env, 0, None).await;
        then_inline_content_is_omitted_with_saved_path(&payload, "UTF-8");
    }

    #[tokio::test]
    async fn download_attachment_rejects_unknown_part_id() {
        // Verifies that requesting a non-existent part_id returns a clear not-found error.
        let env = given_download_env(b"hi", "a.txt", "text/plain");
        let err = when_download_attachment_fails(&env, json!({ "message_id": env.message_id.0.to_string(), "part_id": "999" })).await;
        then_error_mentions(&err, "no attachment found");
    }

    #[tokio::test]
    async fn download_attachment_rejects_unavailable_temp_data() {
        // Verifies that download_attachment errors cleanly when fetch_body returns an attachment with no temp_path.
        let env = given_cached_message_with_attachments(vec![sample_pdf_attachment(None)]);
        let err = when_download_attachment_fails(&env, json!({ "message_id": env.message_id.0.to_string(), "attachment_index": 0 })).await;
        then_error_mentions(&err, "unavailable");
    }

    #[tokio::test]
    async fn download_attachment_rejects_invalid_parameters() {
        // Verifies that malformed UUIDs, negative indices, and empty part_id/save_path are rejected before IMAP fetch.
        let env = given_download_env(b"hi", "a.txt", "text/plain");
        let cases = given_invalid_download_param_cases(&env.message_id);
        then_all_invalid_download_cases_fail_with(&env, &cases).await;
    }

    #[test]
    fn all_tools_registers_download_attachment_schema() {
        // Verifies that download_attachment is registered in the MCP tool list with message_id required.
        let tools = crate::tools::all_tools();
        let tool = when_finding_tool(&tools, "download_attachment");
        then_tool_schema_requires(tool, "message_id");
    }

    // --- Reusable Given / When / Then helpers ---

    struct TestEnv {
        message_id: MessageId,
        cached_msg: Arc<Mutex<Message>>,
        remote_body: MessageBody,
        fetch_calls: Arc<AtomicUsize>,
        _temp_dir: TempDirGuard,
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("imt-mcp-test-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_message(message_id: MessageId, body: Option<MessageBody>) -> Message {
        Message {
            id: message_id,
            account_id: AccountId::new(),
            folder_id: FolderId::new(),
            thread_id: None,
            uid: Uid(42),
            headers: MessageHeaders {
                rfc_message_id: Some("<msg@example.com>".into()),
                in_reply_to: None,
                references: vec![],
                from: vec![Address::new("alice@example.com")],
                to: vec![Address::new("bob@example.com")],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: "Quarterly report".into(),
                date: Utc::now(),
            },
            flags: vec![Flag::Seen],
            size: 2048,
            has_attachments: body.as_ref().map(|b| !b.attachments.is_empty()).unwrap_or(true),
            body,
            snippet: "See attached".into(),
            internal_date: Utc::now(),
        }
    }

    fn sample_pdf_attachment(temp_path: Option<PathBuf>) -> Attachment {
        Attachment {
            filename: "report.pdf".into(),
            mime_type: "application/pdf".into(),
            size: 1024,
            part_id: "2".into(),
            content_id: Some("cid-1".into()),
            inline: false,
            temp_path,
        }
    }

    fn given_cached_message_with_attachments(attachments: Vec<Attachment>) -> TestEnv {
        let message_id = MessageId::new();
        let body = MessageBody {
            text_plain: Some("See attached".into()),
            text_html: None,
            attachments,
        };
        TestEnv {
            message_id,
            cached_msg: Arc::new(Mutex::new(sample_message(message_id, Some(body.clone())))),
            remote_body: body,
            fetch_calls: Arc::new(AtomicUsize::new(0)),
            _temp_dir: TempDirGuard::new(),
        }
    }

    fn given_uncached_message_with_remote_attachments(attachments: Vec<Attachment>) -> TestEnv {
        let message_id = MessageId::new();
        let remote_body = MessageBody {
            text_plain: Some("Fetched body".into()),
            text_html: None,
            attachments,
        };
        TestEnv {
            message_id,
            cached_msg: Arc::new(Mutex::new(sample_message(message_id, None))),
            remote_body,
            fetch_calls: Arc::new(AtomicUsize::new(0)),
            _temp_dir: TempDirGuard::new(),
        }
    }

    fn given_download_env(bytes: &[u8], filename: &str, mime_type: &str) -> TestEnv {
        let guard = TempDirGuard::new();
        let src_path = guard.0.join("src_attachment.bin");
        std::fs::write(&src_path, bytes).expect("write source attachment");
        let att = Attachment {
            filename: filename.into(),
            mime_type: mime_type.into(),
            size: bytes.len() as u64,
            part_id: "2".into(),
            content_id: None,
            inline: false,
            temp_path: Some(src_path),
        };
        let message_id = MessageId::new();
        let remote_body = MessageBody {
            text_plain: Some("Body".into()),
            text_html: None,
            attachments: vec![att],
        };
        TestEnv {
            message_id,
            cached_msg: Arc::new(Mutex::new(sample_message(message_id, Some(remote_body.clone())))),
            remote_body,
            fetch_calls: Arc::new(AtomicUsize::new(0)),
            _temp_dir: guard,
        }
    }

    fn given_download_env_with_file_target(
        bytes: &[u8],
        filename: &str,
        mime_type: &str,
    ) -> (TestEnv, PathBuf) {
        let env = given_download_env(bytes, filename, mime_type);
        let dest = env._temp_dir.0.join("nested").join("saved.bin");
        (env, dest)
    }

    fn given_download_env_with_dir_target(
        bytes: &[u8],
        filename: &str,
        mime_type: &str,
    ) -> (TestEnv, PathBuf) {
        let env = given_download_env(bytes, filename, mime_type);
        let dir = env._temp_dir.0.join("out_dir");
        std::fs::create_dir_all(&dir).expect("create target dir");
        (env, dir)
    }

    fn given_download_env_with_nonexistent_dir_target(
        bytes: &[u8],
        filename: &str,
        mime_type: &str,
    ) -> (TestEnv, PathBuf) {
        let env = given_download_env(bytes, filename, mime_type);
        let dir = env._temp_dir.0.join("new_dir");
        (env, dir)
    }

    fn given_invalid_download_param_cases(message_id: &MessageId) -> Vec<(Value, &'static str)> {
        let mid = message_id.0.to_string();
        vec![
            (json!({ "message_id": "not-a-uuid", "attachment_index": 0 }), "invalid message_id UUID"),
            (json!({ "message_id": mid, "attachment_index": -1 }), "non-negative integer"),
            (json!({ "message_id": mid, "part_id": "   " }), "part_id must be a non-empty string"),
            (json!({ "message_id": mid, "attachment_index": 0, "save_path": "  " }), "save_path must be a non-empty string"),
        ]
    }

    fn parse_tool_ok_json(val: Value) -> Value {
        assert_eq!(val["isError"], Value::Bool(false));
        let text = val["content"][0]["text"].as_str().expect("tool text");
        serde_json::from_str(text).expect("valid JSON payload")
    }

    async fn when_read_message_is_called(env: &TestEnv) -> Value {
        let cached = env.cached_msg.clone();
        let cached_for_fetch = env.cached_msg.clone();
        let remote_body = env.remote_body.clone();
        let fetch_calls = env.fetch_calls.clone();

        let res = read_message_with(
            env.message_id,
            move |_id| {
                let cached = cached.clone();
                async move { Ok(cached.lock().unwrap().clone()) }
            },
            move |_id| {
                let cached_for_fetch = cached_for_fetch.clone();
                let remote_body = remote_body.clone();
                let fetch_calls = fetch_calls.clone();
                async move {
                    fetch_calls.fetch_add(1, Ordering::SeqCst);
                    cached_for_fetch.lock().unwrap().body = Some(remote_body.clone());
                    Ok(remote_body)
                }
            },
        )
        .await
        .expect("read_message should succeed");

        parse_tool_ok_json(res)
    }

    async fn when_download_attachment_by_index(
        env: &TestEnv,
        index: usize,
        save_path: Option<&PathBuf>,
    ) -> Value {
        let mut params = json!({
            "message_id": env.message_id.0.to_string(),
            "attachment_index": index,
        });
        if let Some(p) = save_path {
            params["save_path"] = json!(p.to_string_lossy());
        }
        let remote_body = env.remote_body.clone();
        let res = download_attachment_with(params, move |_id| async move { Ok(remote_body) })
            .await
            .expect("download_attachment should succeed");
        parse_tool_ok_json(res)
    }

    async fn when_download_attachment_with_raw_save_path(
        env: &TestEnv,
        index: usize,
        save_path: &str,
    ) -> Value {
        let params = json!({
            "message_id": env.message_id.0.to_string(),
            "attachment_index": index,
            "save_path": save_path,
        });
        let remote_body = env.remote_body.clone();
        let res = download_attachment_with(params, move |_id| async move { Ok(remote_body) })
            .await
            .expect("download_attachment should succeed");
        parse_tool_ok_json(res)
    }

    async fn when_download_attachment_by_part_id(
        env: &TestEnv,
        part_id: &str,
        save_path: Option<&PathBuf>,
    ) -> Value {
        let mut params = json!({
            "message_id": env.message_id.0.to_string(),
            "part_id": part_id,
        });
        if let Some(p) = save_path {
            params["save_path"] = json!(p.to_string_lossy());
        }
        let remote_body = env.remote_body.clone();
        let res = download_attachment_with(params, move |_id| async move { Ok(remote_body) })
            .await
            .expect("download_attachment should succeed");
        parse_tool_ok_json(res)
    }

    async fn when_download_attachment_fails(env: &TestEnv, params: Value) -> anyhow::Error {
        let remote_body = env.remote_body.clone();
        download_attachment_with(params, move |_id| async move { Ok(remote_body) })
            .await
            .expect_err("download_attachment should fail")
    }

    fn when_finding_tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
        tools
            .iter()
            .find(|t| t["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("tool {name} not registered in all_tools()"))
    }

    fn then_attachment_metadata_matches(payload: &Value, env: &TestEnv, expected_fetches: usize) {
        assert_eq!(env.fetch_calls.load(Ordering::SeqCst), expected_fetches);
        let atts = payload["attachments"].as_array().expect("attachments array");
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0]["index"], 0);
        assert_eq!(atts[0]["part_id"], "2");
        assert_eq!(atts[0]["filename"], "report.pdf");
        assert_eq!(atts[0]["content_type"], "application/pdf");
        assert_eq!(atts[0]["size"], 1024);
        assert_eq!(atts[0]["inline"], false);
        assert_eq!(atts[0]["content_id"], "cid-1");
    }

    fn then_attachments_list_is_empty(payload: &Value) {
        let atts = payload["attachments"].as_array().expect("attachments array");
        assert!(atts.is_empty());
    }

    fn then_attachment_is_saved_with_bytes(payload: &Value, expected_path: &PathBuf, expected: &[u8]) {
        assert_eq!(payload["saved_path"].as_str(), Some(expected_path.to_string_lossy().as_ref()));
        assert!(payload.get("content").is_none());
        let written = std::fs::read(expected_path).expect("read saved attachment");
        assert_eq!(written, expected);
    }

    fn then_inline_text_content_matches(payload: &Value, expected: &str) {
        assert_eq!(payload["encoding"], "utf-8");
        assert_eq!(payload["content"], expected);
    }

    fn then_inline_content_is_omitted_with_saved_path(payload: &Value, reason_substr: &str) {
        assert!(payload.get("content").is_none());
        let reason = payload["inline_omitted_reason"]
            .as_str()
            .expect("inline_omitted_reason");
        assert!(
            reason.contains(reason_substr),
            "expected reason to contain '{reason_substr}', got '{reason}'"
        );
        let saved = payload["saved_path"].as_str().expect("saved_path");
        assert!(std::path::Path::new(saved).exists());
    }

    fn then_error_mentions(err: &anyhow::Error, expected: &str) {
        assert!(
            err.to_string().contains(expected),
            "expected error containing '{expected}', got: {err}"
        );
    }

    async fn then_all_invalid_download_cases_fail_with(
        env: &TestEnv,
        cases: &[(Value, &str)],
    ) {
        for (params, expected) in cases {
            let err = when_download_attachment_fails(env, params.clone()).await;
            then_error_mentions(&err, expected);
        }
    }

    fn then_tool_schema_requires(tool: &Value, field: &str) {
        let req = tool["inputSchema"]["required"]
            .as_array()
            .expect("required array");
        assert!(req.iter().any(|v| v.as_str() == Some(field)));
    }
}
