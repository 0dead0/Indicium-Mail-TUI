//! Tool: sync_folder - Explicit one-shot IMAP sync for a folder.

use std::future::Future;

use anyhow::Context;
use serde_json::Value;
use uuid::Uuid;

use imt_core::{AccountId, FolderId};
use imt_store::{FolderRepo, StoreError};
use imt_sync::{SyncError, SyncFolderOutcome};

use crate::protocol::tool_ok;
use crate::McpContext;

/// Parse and validate MCP `sync_folder` arguments.
pub(crate) fn parse_sync_folder_args(params: &Value) -> anyhow::Result<(AccountId, FolderId)> {
    let account_id_str = params
        .get("account_id")
        .and_then(|v| v.as_str())
        .context("missing required parameter: account_id")?;
    let folder_id_str = params
        .get("folder_id")
        .and_then(|v| v.as_str())
        .context("missing required parameter: folder_id")?;

    let account_uuid = Uuid::parse_str(account_id_str)
        .with_context(|| format!("invalid account_id UUID: {account_id_str}"))?;
    let folder_uuid = Uuid::parse_str(folder_id_str)
        .with_context(|| format!("invalid folder_id UUID: {folder_id_str}"))?;

    Ok((AccountId(account_uuid), FolderId(folder_uuid)))
}

/// Map a folder-repo get into the owning account id with a clear not-found error.
pub(crate) fn account_id_from_folder_get(
    result: Result<imt_core::Folder, StoreError>,
) -> anyhow::Result<AccountId> {
    match result {
        Ok(folder) => Ok(folder.account_id),
        Err(StoreError::NotFound) => anyhow::bail!("folder_id not found"),
        Err(e) => Err(e.into()),
    }
}

/// Map engine errors so a vanished folder stays `folder_id not found` (TOCTOU).
pub(crate) fn map_sync_folder_engine_error(err: SyncError) -> anyhow::Error {
    let mut cause = &err;
    while let SyncError::Shared(shared) = cause {
        cause = shared;
    }
    match cause {
        SyncError::Store(StoreError::NotFound) => anyhow::anyhow!("folder_id not found"),
        _ => err.into(),
    }
}

/// MCP success text for a completed (non-Err) sync_folder call.
pub(crate) fn tool_text_for_sync_outcome(outcome: SyncFolderOutcome) -> &'static str {
    match outcome {
        SyncFolderOutcome::Synced => "Folder synced",
        SyncFolderOutcome::SkippedNonSelectable => "Folder skipped (not selectable)",
    }
}

/// Ensure the folder exists and belongs to `account_id`, then run `sync`.
pub(crate) async fn sync_folder_with<Lookup, Sync, LookupFut, SyncFut>(
    account_id: AccountId,
    folder_id: FolderId,
    lookup_folder_account: Lookup,
    sync: Sync,
) -> anyhow::Result<Value>
where
    Lookup: FnOnce(FolderId) -> LookupFut,
    Sync: FnOnce(AccountId, FolderId) -> SyncFut,
    LookupFut: Future<Output = anyhow::Result<AccountId>>,
    SyncFut: Future<Output = anyhow::Result<SyncFolderOutcome>>,
{
    let folder_account = lookup_folder_account(folder_id).await?;
    if folder_account != account_id {
        anyhow::bail!("folder_id does not belong to account_id");
    }
    let outcome = sync(account_id, folder_id).await?;
    Ok(tool_ok(tool_text_for_sync_outcome(outcome)))
}

/// Trigger an explicit one-shot IMAP sync for a specific folder.
pub async fn sync_folder(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let (account_id, folder_id) = parse_sync_folder_args(&params)?;
    let pool = ctx.db.pool();
    sync_folder_with(
        account_id,
        folder_id,
        |fid| async move { account_id_from_folder_get(FolderRepo::new(pool).get(fid).await) },
        |aid, fid| async move {
            match ctx.engine.sync_folder(aid, fid).await {
                Ok(outcome) => Ok(outcome),
                Err(e) => Err(map_sync_folder_engine_error(e)),
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn parse_sync_folder_args_accepts_valid_uuids() {
        // Given: valid account_id and folder_id
        let account = Uuid::new_v4();
        let folder = Uuid::new_v4();
        let params = serde_json::json!({
            "account_id": account.to_string(),
            "folder_id": folder.to_string(),
        });

        // When: args are parsed
        let (aid, fid) = parse_sync_folder_args(&params).expect("parse");

        // Then: typed ids match
        assert_eq!(aid.0, account);
        assert_eq!(fid.0, folder);
    }

    #[test]
    fn parse_sync_folder_args_rejects_missing_folder_id() {
        // Given: only account_id
        let params = serde_json::json!({ "account_id": Uuid::new_v4().to_string() });

        // When: args are parsed
        let err = parse_sync_folder_args(&params).expect_err("missing folder_id");

        // Then: clear parameter error
        assert!(err.to_string().contains("folder_id"));
    }

    #[test]
    fn parse_sync_folder_args_rejects_missing_account_id() {
        // Given: only folder_id
        let params = serde_json::json!({ "folder_id": Uuid::new_v4().to_string() });

        // When: args are parsed
        let err = parse_sync_folder_args(&params).expect_err("missing account_id");

        // Then: clear parameter error
        assert!(err.to_string().contains("account_id"));
    }

    #[test]
    fn parse_sync_folder_args_rejects_invalid_account_uuid() {
        // Given: invalid account_id
        let params = serde_json::json!({
            "account_id": "not-a-uuid",
            "folder_id": Uuid::new_v4().to_string(),
        });

        // When: args are parsed
        let err = parse_sync_folder_args(&params).expect_err("bad uuid");

        // Then: UUID error
        assert!(err.to_string().contains("account_id"));
    }

    #[test]
    fn parse_sync_folder_args_rejects_invalid_folder_uuid() {
        // Given: invalid folder_id
        let params = serde_json::json!({
            "account_id": Uuid::new_v4().to_string(),
            "folder_id": "not-a-uuid",
        });

        // When: args are parsed
        let err = parse_sync_folder_args(&params).expect_err("bad uuid");

        // Then: UUID error mentioning folder_id
        assert!(err.to_string().contains("folder_id"));
    }

    #[test]
    fn account_id_from_folder_get_maps_not_found() {
        // Given: folder lookup miss
        let result = Err(StoreError::NotFound);

        // When: mapped for MCP
        let err = account_id_from_folder_get(result).expect_err("not found");

        // Then: clear folder_id not found
        assert!(err.to_string().contains("folder_id not found"));
    }

    #[test]
    fn account_id_from_folder_get_returns_owner() {
        // Given: a stored folder row
        let account = AccountId::new();
        let folder = imt_core::Folder {
            id: FolderId::new(),
            account_id: account,
            path: "INBOX".into(),
            name: "INBOX".into(),
            role: imt_core::FolderRole::Inbox,
            uid_validity: 1,
            uid_next: 1,
            message_count: 0,
            unread_count: 0,
        };

        // When: mapped for MCP
        let got = account_id_from_folder_get(Ok(folder)).expect("owner");

        // Then: owning account id
        assert_eq!(got, account);
    }

    #[test]
    fn map_sync_folder_engine_error_maps_store_not_found() {
        // Given: engine get after MCP lookup races to NotFound
        let err = SyncError::Store(StoreError::NotFound);

        // When: mapped for MCP
        let mapped = map_sync_folder_engine_error(err);

        // Then: same clear not-found wording
        assert!(mapped.to_string().contains("folder_id not found"));
    }

    #[test]
    fn tool_text_for_sync_outcome_distinguishes_skip() {
        // Given: synced vs non-selectable skip
        // When: texts are chosen
        // Then: agents can tell them apart
        assert_eq!(
            tool_text_for_sync_outcome(SyncFolderOutcome::Synced),
            "Folder synced"
        );
        assert_eq!(
            tool_text_for_sync_outcome(SyncFolderOutcome::SkippedNonSelectable),
            "Folder skipped (not selectable)"
        );
    }

    #[tokio::test]
    async fn sync_folder_with_runs_sync_when_folder_belongs_to_account() {
        // Given: folder owned by the given account
        let account = AccountId::new();
        let folder = FolderId::new();
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_b = sync_calls.clone();

        // When: sync_folder_with runs
        let result = sync_folder_with(
            account,
            folder,
            |_| async move { Ok(account) },
            |_aid, _fid| {
                let sync_calls_b = sync_calls_b.clone();
                async move {
                    sync_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(SyncFolderOutcome::Synced)
                }
            },
        )
        .await
        .expect("should succeed");

        // Then: sync ran once and success payload is returned
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            result["content"][0]["text"].as_str(),
            Some("Folder synced")
        );
    }

    #[tokio::test]
    async fn sync_folder_with_reports_non_selectable_skip() {
        // Given: folder owned but engine skips non-selectable
        let account = AccountId::new();
        let folder = FolderId::new();

        // When: sync_folder_with runs
        let result = sync_folder_with(
            account,
            folder,
            |_| async move { Ok(account) },
            |_aid, _fid| async move { Ok(SyncFolderOutcome::SkippedNonSelectable) },
        )
        .await
        .expect("skip is success");

        // Then: distinct skip text, not "Folder synced"
        assert_eq!(
            result["content"][0]["text"].as_str(),
            Some("Folder skipped (not selectable)")
        );
    }

    #[tokio::test]
    async fn sync_folder_with_rejects_folder_from_other_account() {
        // Given: folder belongs to a different account
        let account = AccountId::new();
        let other = AccountId::new();
        let folder = FolderId::new();
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls_b = sync_calls.clone();

        // When: sync_folder_with runs
        let err = sync_folder_with(
            account,
            folder,
            |_| async move { Ok(other) },
            |_aid, _fid| {
                let sync_calls_b = sync_calls_b.clone();
                async move {
                    sync_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(SyncFolderOutcome::Synced)
                }
            },
        )
        .await
        .expect_err("should reject ownership mismatch");

        // Then: no sync and clear ownership error
        assert_eq!(sync_calls.load(Ordering::SeqCst), 0);
        assert!(err.to_string().contains("does not belong"));
    }
}
