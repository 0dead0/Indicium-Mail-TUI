//! Tools: move_message, delete_message - Move and delete messages.

use std::future::Future;

use anyhow::Context;
use serde_json::Value;
use uuid::Uuid;

use imt_core::{Flag, FolderId, FolderRole, MessageId};
use imt_store::{FolderRepo, MessageRepo};

use crate::protocol::tool_ok;
use crate::McpContext;

/// Set `$Junk`, then move. If the move fails, clear `$Junk` best-effort so the
/// message is not left half-marked in the source folder.
async fn mark_as_spam_sequence<Set, Move, Clear, SetFut, MoveFut, ClearFut>(
    set_spam: Set,
    move_to_junk: Move,
    clear_spam: Clear,
) -> anyhow::Result<()>
where
    Set: FnOnce() -> SetFut,
    Move: FnOnce() -> MoveFut,
    Clear: FnOnce() -> ClearFut,
    SetFut: Future<Output = anyhow::Result<()>>,
    MoveFut: Future<Output = anyhow::Result<()>>,
    ClearFut: Future<Output = anyhow::Result<()>>,
{
    set_spam().await?;
    match move_to_junk().await {
        Ok(()) => Ok(()),
        Err(move_err) => match clear_spam().await {
            Ok(()) => Err(move_err).context("move to Junk failed after setting $Junk; $Junk cleared"),
            Err(clear_err) => Err(move_err).context(format!(
                "move to Junk failed after setting $Junk; also failed to clear $Junk: {clear_err}"
            )),
        },
    }
}

/// Move a message to a different folder.
pub async fn move_message(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let msg_id_str = params["message_id"]
        .as_str()
        .context("message_id required")?;
    let msg_uuid = Uuid::parse_str(msg_id_str).context("invalid message_id UUID")?;
    let message_id = MessageId(msg_uuid);

    let folder_id_str = params["folder_id"]
        .as_str()
        .context("folder_id required")?;
    let folder_uuid = Uuid::parse_str(folder_id_str).context("invalid folder_id UUID")?;
    let folder_id = FolderId(folder_uuid);

    ctx.engine.move_message(message_id, folder_id).await?;

    Ok(tool_ok("Message moved"))
}

/// Delete a message by moving it to the Trash folder.
pub async fn delete_message(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let id_str = params["message_id"]
        .as_str()
        .context("message_id required")?;
    let uuid = Uuid::parse_str(id_str).context("invalid UUID")?;
    let message_id = MessageId(uuid);

    let pool = ctx.db.pool();
    let msg = MessageRepo::new(pool).get(message_id).await?;
    let folders = FolderRepo::new(pool).list_by_account(msg.account_id).await?;

    let trash = folders.iter().find(|f| f.role == FolderRole::Trash);

    match trash {
        Some(trash_folder) => {
            ctx.engine
                .move_message(message_id, trash_folder.id)
                .await?;
            Ok(tool_ok("Message moved to Trash"))
        }
        None => Ok(tool_ok(
            "No Trash folder found - message kept on server",
        )),
    }
}

/// Mark a message as spam: set `$Junk` and move to Junk/Spam.
pub async fn mark_as_spam(ctx: &McpContext, params: Value) -> anyhow::Result<Value> {
    let id_str = params["message_id"]
        .as_str()
        .context("message_id required")?;
    let uuid = Uuid::parse_str(id_str).context("invalid UUID")?;
    let message_id = MessageId(uuid);

    let pool = ctx.db.pool();
    let msg = MessageRepo::new(pool).get(message_id).await?;
    let folders = FolderRepo::new(pool).list_by_account(msg.account_id).await?;
    let junk = folders
        .iter()
        .find(|f| f.role == FolderRole::Junk)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No Junk folder configured - cannot mark as spam. Move to a folder instead."
            )
        })?;

    let junk_id = junk.id;
    mark_as_spam_sequence(
        || async {
            ctx.engine
                .set_flag(message_id, Flag::spam(), true)
                .await
                .map_err(Into::into)
        },
        || async {
            ctx.engine
                .move_message(message_id, junk_id)
                .await
                .map_err(Into::into)
        },
        || async {
            ctx.engine
                .set_flag(message_id, Flag::spam(), false)
                .await
                .map_err(Into::into)
        },
    )
    .await?;

    Ok(tool_ok("Marked as spam and moved to Junk"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn mark_as_spam_sequence_clears_flag_when_move_fails() {
        // Given: set $Junk succeeds and move to Junk fails
        let clear_calls = Arc::new(AtomicUsize::new(0));
        let clear_calls_b = clear_calls.clone();

        // When: mark-as-spam sequence runs
        let err = mark_as_spam_sequence(
            || async { Ok(()) },
            || async { Err(anyhow::anyhow!("move failed")) },
            || {
                let clear_calls_b = clear_calls_b.clone();
                async move {
                    clear_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("should fail when move fails");

        // Then: $Junk is cleared and the error is returned
        assert_eq!(clear_calls.load(Ordering::SeqCst), 1);
        assert!(
            err.to_string().contains("move"),
            "error should mention move failure: {err}"
        );
    }

    #[tokio::test]
    async fn mark_as_spam_sequence_does_not_clear_on_success() {
        // Given: set and move both succeed
        let clear_calls = Arc::new(AtomicUsize::new(0));
        let clear_calls_b = clear_calls.clone();

        // When: mark-as-spam sequence runs
        mark_as_spam_sequence(
            || async { Ok(()) },
            || async { Ok(()) },
            || {
                let clear_calls_b = clear_calls_b.clone();
                async move {
                    clear_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect("should succeed");

        // Then: clear is not invoked
        assert_eq!(clear_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mark_as_spam_sequence_skips_move_when_set_flag_fails() {
        // Given: set $Junk fails
        let move_calls = Arc::new(AtomicUsize::new(0));
        let clear_calls = Arc::new(AtomicUsize::new(0));
        let move_calls_b = move_calls.clone();
        let clear_calls_b = clear_calls.clone();

        // When: mark-as-spam sequence runs
        let err = mark_as_spam_sequence(
            || async { Err(anyhow::anyhow!("set flag failed")) },
            || {
                let move_calls_b = move_calls_b.clone();
                async move {
                    move_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
            || {
                let clear_calls_b = clear_calls_b.clone();
                async move {
                    clear_calls_b.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("should fail when set flag fails");

        // Then: move and clear are not invoked
        assert!(err.to_string().contains("set flag"));
        assert_eq!(move_calls.load(Ordering::SeqCst), 0);
        assert_eq!(clear_calls.load(Ordering::SeqCst), 0);
    }
}
